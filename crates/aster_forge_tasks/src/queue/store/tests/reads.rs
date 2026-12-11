//! Reads, and rows written outside the store.

#![expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test, each scenario reads top to bottom, and a backend not named holds no unreadable value"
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
    the_decodable_condition_matches_the_decoding(backend).await;
    a_page_is_at_most_the_list_limit(backend).await;
}

/// A listing asked for more than `TASK_LIST_MAX_LIMIT` tasks returns that many, and its cursor
/// goes on below the last.
async fn a_page_is_at_most_the_list_limit(backend: Backend) {
    use crate::queue::store::query::TASK_LIST_MAX_LIMIT;

    let tasks = Tasks::open(backend).await;
    let mut ids = Vec::new();
    for _ in 0..=TASK_LIST_MAX_LIMIT {
        ids.push(tasks.enqueue(at(0), task("render")).await.row.id);
    }
    let page = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, u64::MAX)
        .await
        .expect("list");
    assert_eq!(
        u64::try_from(page.tasks.len()).expect("length"),
        TASK_LIST_MAX_LIMIT
    );
    assert_eq!(page.next_before, ids.get(1).copied());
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
                .list(&NAMESPACE, &filter, before, limit)
                .await
                .expect("list")
                .tasks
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
        .list(&OTHER_NAMESPACE, &TaskListFilter::default(), None, 10)
        .await
        .expect("list")
        .tasks;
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

/// A status or attempt count no Forge version writes fails the read of that task; a claim never
/// selects it, so it takes no slot, a listing reports it and lists the rest, and once repaired in
/// place the next claim takes it, with no read in between.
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
        .list(&NAMESPACE, &TaskListFilter::default(), None, 10)
        .await
        .expect("a page with a corrupt task still lists");
    assert_eq!(
        listing
            .tasks
            .iter()
            .map(|task| task.row.id)
            .collect::<Vec<_>>(),
        [healthy.row.id]
    );
    assert_eq!(
        listing.undecodable,
        [UndecodableTask {
            id: broken.row.id,
            column: Some("attempt_count")
        }]
    );
    assert_eq!(listing.next_before, None, "the page was not full");
    let first = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, 1)
        .await
        .expect("list");
    assert_eq!(
        first.next_before,
        Some(healthy.row.id),
        "a full page goes on below its last row"
    );
    let second = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), first.next_before, 1)
        .await
        .expect("list");
    assert!(second.tasks.is_empty(), "{second:?}");
    assert_eq!(
        second.undecodable.len(),
        1,
        "the corrupt task is on its page"
    );

    // Repaired in place, the next claim takes it: nothing reads it first.
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = 0 WHERE id = {}",
            broken.row.id
        ))
        .await
        .expect("repair");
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

/// The claims' and purges' SQL condition selects exactly the rows the store reads and decodes,
/// for every known way a row written outside the store can be wrong (and the ways it may differ
/// and still decode): values the lifecycle refuses, values the driver cannot read at all (per
/// backend), and status spellings `MySQL`'s collation would equate. The condition is read with
/// the id alone, so it never decodes the row it judges.
async fn the_decodable_condition_matches_the_decoding(backend: Backend) {
    use crate::queue::store::entity::task::{Column, Entity};
    use crate::queue::store::row::decodable;
    use sea_orm::{
        ColumnTrait as _, DatabaseBackend, EntityTrait as _, QueryFilter as _, QuerySelect as _,
    };

    let tasks = Tasks::open(backend).await;
    let finished = "finished_at = created_at";
    let mut cases = vec![
        ("status = 'paused'".to_owned(), false),
        ("status = 'Pending'".to_owned(), false),
        ("status = 'pending '".to_owned(), false),
        ("attempt_count = -1".to_owned(), false),
        ("attempt_count = 2147483647".to_owned(), true),
        (
            format!("status = 'failed', failure_retry = 'maybe', {finished}"),
            false,
        ),
        (
            format!("status = 'failed', failure_retry = 'Manual', {finished}"),
            false,
        ),
        (
            format!("status = 'failed', failure_retry = NULL, {finished}"),
            true,
        ),
        (
            format!("status = 'failed', failure_retry = 'manual', {finished}"),
            true,
        ),
        (
            format!("status = 'canceled', failure_retry = 'maybe', {finished}"),
            true,
        ),
        ("status = 'succeeded'".to_owned(), false),
        ("processing_token = -5".to_owned(), true),
        (
            "lease_expires_at = NULL, status = 'processing'".to_owned(),
            true,
        ),
    ];
    let unreadable: &[&str] = match tasks.db.get_database_backend() {
        DatabaseBackend::Sqlite => &[
            "attempt_count = 2147483648",
            "next_run_at = 'not a time'",
            "status = 'processing', lease_expires_at = 'not a time'",
        ],
        DatabaseBackend::Postgres => &[
            "next_run_at = '-infinity'",
            "status = 'canceled', finished_at = 'infinity'",
        ],
        _ => &[],
    };
    cases.extend(
        unreadable
            .iter()
            .map(|change| ((*change).to_owned(), false)),
    );
    let backend = tasks.db.get_database_backend();
    for (change, decodes) in cases {
        let queued = tasks.enqueue(at(0), task("render")).await;
        let id = queued.row.id;
        tasks
            .db
            .execute_sql(&format!(
                "UPDATE aster_forge_tasks SET {change} WHERE id = {id}"
            ))
            .await
            .expect("change");
        let read = tasks.store.find(&NAMESPACE, id).await;
        assert!(
            matches!(
                (&read, decodes),
                (Ok(Some(_)), true) | (Err(TaskStoreError::CorruptRow { .. }), false)
            ),
            "{change}: {read:?}"
        );
        let selected: Option<i64> = Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::Id.eq(id))
            .filter(decodable(backend))
            .into_tuple()
            .one(&tasks.db)
            .await
            .expect("read");
        assert_eq!(
            selected.is_some(),
            decodes,
            "{change}: the condition agrees with the decoding"
        );
        tasks
            .db
            .execute_sql(&format!("DELETE FROM aster_forge_tasks WHERE id = {id}"))
            .await
            .expect("clean");
    }
    tasks.close().await;
}
