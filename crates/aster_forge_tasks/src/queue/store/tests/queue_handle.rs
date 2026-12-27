//! The queue handle over the store: typed enqueue and ensure, cancellation and retry outcomes,
//! decoding by kind, and pages with their total.

#![expect(
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_api::{IdCursor, PageLimit};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::with_transaction;
use serde::{Deserialize, Serialize};

use super::enqueue::{claim_cancellation_one, claim_one};
use super::*;
use crate::queue::handle::TaskKindFilter;
use crate::queue::store::apply::{FailureWrite, TaskChange};
use crate::{
    CancelOutcome, Enqueued, NewTask, RetryOutcome, TaskEntry, TaskFilter, TaskKind, TaskKindName,
    TaskQueue, TaskRetryClass, TaskStatus, TaskStepSpec, TaskStepStatus, TaskStoreError,
};

pub(super) async fn contract(backend: Backend) {
    typed_tasks_round_trip(backend).await;
    cancellation_outcomes(backend).await;
    retry_outcomes(backend).await;
    pages_carry_their_total_and_cursor(backend).await;
    a_page_reports_the_size_it_used(backend).await;
    purges_take_the_list_filter(backend).await;
    counts_match_the_list_totals(backend).await;
}

/// A page's tasks by id: `Ok` for a task, `Err` for one that does not decode.
fn entry_ids(entries: &[TaskEntry]) -> Vec<Result<i64, i64>> {
    entries
        .iter()
        .map(|entry| match entry {
            TaskEntry::Task(task) => Ok(task.id()),
            TaskEntry::Undecodable(id) => Err(*id),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Archive {
    name: String,
}

struct Compress;
impl TaskKind for Compress {
    const KIND: TaskKindName = TaskKindName::new("render");
    const STEPS: &'static [TaskStepSpec] = &[
        TaskStepSpec {
            key: "collect",
            title: "Collect",
        },
        TaskStepSpec {
            key: "write",
            title: "Write",
        },
    ];
    type Payload = Archive;
    type Output = u64;
}

struct Thumbnail;
impl TaskKind for Thumbnail {
    const KIND: TaskKindName = TaskKindName::new("thumbnail");
    type Payload = String;
    type Output = ();
}

fn queue(tasks: &Tasks) -> TaskQueue {
    TaskQueue::new(tasks.store.clone(), NAMESPACE)
}

fn archive(name: &str) -> NewTask<Compress> {
    NewTask::new(
        format!("Compress {name}"),
        Archive {
            name: name.to_owned(),
        },
    )
}

/// A typed task queues in the caller's transaction with its kind's steps, reads back with its
/// payload decoded as its kind's (and as no other kind's), a dedupe key returns the live task,
/// and an ensure keeps one live task per target.
async fn typed_tasks_round_trip(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    tasks.at(at(0));
    let enqueued = with_transaction(&tasks.db, async |txn| {
        queue
            .enqueue_in(txn, archive("photos").dedupe("archive:1").subject("user:7"))
            .await
    })
    .await
    .expect("enqueue");
    let Enqueued::Created(view) = enqueued else {
        panic!("{enqueued:?}")
    };
    assert_eq!(view.kind(), "render");
    assert!(view.is::<Compress>());
    assert_eq!(view.subject(), Some("user:7"));
    assert_eq!(
        view.payload::<Compress>().expect("payload"),
        Some(Archive {
            name: "photos".to_owned()
        })
    );
    assert_eq!(view.payload::<Thumbnail>().expect("another kind"), None);
    let steps = view.steps().expect("steps");
    assert_eq!(
        steps
            .iter()
            .map(|step| (step.key.as_str(), step.status))
            .collect::<Vec<_>>(),
        [
            ("collect", TaskStepStatus::Active),
            ("write", TaskStepStatus::Pending)
        ]
    );
    let again = with_transaction(&tasks.db, async |txn| {
        queue
            .enqueue_in(txn, archive("again").dedupe("archive:1"))
            .await
    })
    .await
    .expect("enqueue");
    assert_eq!(again, Enqueued::Deduplicated(view.clone()));
    #[cfg(feature = "test-support")]
    let mut woken = queue.wakeup.observe();
    let first = queue
        .ensure(NewTask::<Thumbnail>::new("Thumb", "a.png".to_owned()).target("file:1"))
        .await
        .expect("ensure");
    #[cfg(feature = "test-support")]
    assert!(woken.take(), "an ensure that queues wakes the consumers");
    let second = queue
        .ensure(NewTask::<Thumbnail>::new("Thumb", "a.png".to_owned()).target("file:1"))
        .await
        .expect("ensure");
    assert_eq!(first.as_str(), "enqueued");
    assert_eq!(second.as_str(), "already_active");
    assert_eq!(second.task().id(), first.task().id());
    assert_eq!(
        queue.find(view.id()).await.expect("find"),
        Some(view),
        "find reads what the enqueue returned"
    );
    tasks.close().await;
}

/// A queued task and a running one are both asked to stop (a consumer finishes each), a second
/// request is already requested, a succeeded task is finished, and an unknown id is not found.
async fn cancellation_outcomes(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    let queued = tasks.enqueue(at(0), task("render")).await;
    tasks.enqueue(at(0), task("thumbnail")).await;
    let running = claim_one(&tasks, at(1), "thumbnail").await;
    tasks.enqueue(at(0), task("archive")).await;
    let done = claim_one(&tasks, at(1), "archive").await;
    tasks
        .at(at(2))
        .apply(
            &NAMESPACE,
            done.row.id,
            &TaskChange::Succeed {
                token: done.state.token,
                output_json: "null",
                progress: &crate::queue::store::apply::ProgressWrite::default(),
            },
        )
        .await
        .expect("succeed");
    tasks.at(at(2));
    let cancel = |id: i64| {
        let queue = queue.clone();
        let db = tasks.db.clone();
        async move {
            with_transaction(&db, async |txn| queue.cancel_in(txn, id).await)
                .await
                .expect("cancel")
        }
    };
    assert!(
        matches!(cancel(queued.row.id).await, CancelOutcome::Requested(view)
            if view.id() == queued.row.id && view.lifecycle().phase.status() == TaskStatus::Canceling),
        "a queued task is not finished here: a consumer finishes it"
    );
    assert!(
        matches!(
            cancel(queued.row.id).await,
            CancelOutcome::AlreadyRequested(_)
        ),
        "a second request is already requested"
    );
    assert!(matches!(
        cancel(done.row.id).await,
        CancelOutcome::Finished(_)
    ));
    assert!(matches!(
        cancel(running.row.id).await,
        CancelOutcome::Requested(_)
    ));
    assert!(matches!(
        cancel(running.row.id).await,
        CancelOutcome::AlreadyRequested(_)
    ));
    assert_eq!(cancel(i64::MAX).await, CancelOutcome::NotFound);
    tasks.close().await;
}

/// A failed task an operator may retry is queued again with its steps started over; a task that
/// did not fail, and one whose failure allows no retry, are refused; an unknown id is not found.
async fn retry_outcomes(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    tasks.at(at(0));
    let enqueued = with_transaction(&tasks.db, async |txn| {
        queue.enqueue_in(txn, archive("photos")).await
    })
    .await
    .expect("enqueue");
    let Enqueued::Created(view) = enqueued else {
        panic!("{enqueued:?}")
    };
    let fail = |class: TaskRetryClass, token| TaskChange::Fail {
        token,
        class,
        max_attempts: NonZeroU32::MIN,
        retry_delay: Duration::ZERO,
        failure: FailureWrite {
            code: "boom",
            message: "it broke",
            steps_json: None,
        },
    };
    let claimed = claim_one(&tasks, at(1), "render").await;
    tasks
        .at(at(2))
        .apply(
            &NAMESPACE,
            view.id(),
            &fail(TaskRetryClass::Manual, claimed.state.token),
        )
        .await
        .expect("fail");
    let retry = |id: i64| {
        let queue = queue.clone();
        let db = tasks.db.clone();
        async move {
            with_transaction(&db, async |txn| queue.retry_in(txn, id).await)
                .await
                .expect("retry")
        }
    };
    let RetryOutcome::Requeued(requeued) = retry(view.id()).await else {
        panic!("not requeued")
    };
    assert_eq!(requeued.lifecycle().attempts, 0);
    assert_eq!(requeued.error(), None);
    assert_eq!(
        requeued
            .steps()
            .expect("steps")
            .iter()
            .map(|step| step.status)
            .collect::<Vec<_>>(),
        [TaskStepStatus::Active, TaskStepStatus::Pending],
        "the steps start over"
    );
    assert!(matches!(retry(view.id()).await, RetryOutcome::NotFailed(_)));
    let claimed = claim_one(&tasks, at(3), "render").await;
    tasks
        .at(at(4))
        .apply(
            &NAMESPACE,
            view.id(),
            &fail(TaskRetryClass::Never, claimed.state.token),
        )
        .await
        .expect("fail");
    assert!(matches!(
        retry(view.id()).await,
        RetryOutcome::NotRetryable(_)
    ));
    assert_eq!(retry(i64::MAX).await, RetryOutcome::NotFound);
    tasks.close().await;
}

/// A page lists newest first with the total matching its filter and the cursor of the next page;
/// filters by kind, status and subject narrow both; an undecodable task is reported by id.
async fn pages_carry_their_total_and_cursor(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    let mut ids = Vec::new();
    for subject in ["user:1", "user:2", "user:1"] {
        ids.push(
            tasks
                .enqueue(
                    at(0),
                    super::super::enqueue::NewTaskRow {
                        subject: Some(subject),
                        ..task("render")
                    },
                )
                .await
                .row
                .id,
        );
    }
    let thumbnail = tasks.enqueue(at(0), task("thumbnail")).await.row.id;
    let all = TaskFilter::default();
    let first = queue
        .list(&all, PageLimit::new(2, u64::MAX), None)
        .await
        .expect("list");
    assert_eq!(first.total, 4);
    assert_eq!(first.items.len(), 2);
    let next = first.next_cursor.clone().expect("a next page");
    let second = queue
        .list(&all, PageLimit::new(2, u64::MAX), Some(&next))
        .await
        .expect("list");
    assert_eq!(second.total, 4, "the total does not depend on the cursor");
    assert_eq!(second.items.len(), 2);
    assert_eq!(second.next_cursor.map(|cursor: IdCursor| cursor.id), None);
    let renders = TaskFilter {
        kind: TaskKindFilter::Only(Compress::KIND),
        subject: Some("user:1"),
        statuses: &[TaskStatus::Pending],
    };
    let page = queue
        .list(&renders, PageLimit::new(10, u64::MAX), None)
        .await
        .expect("list");
    assert_eq!(page.total, 2);
    assert_eq!(entry_ids(&page.items), [Ok(ids[2]), Ok(ids[0])]);
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id = {}",
            ids[1]
        ))
        .await
        .expect("corrupt");
    let page = queue
        .list(&all, PageLimit::new(10, u64::MAX), None)
        .await
        .expect("list");
    assert_eq!(
        entry_ids(&page.items),
        [Ok(thumbnail), Ok(ids[2]), Err(ids[1]), Ok(ids[0])],
        "the undecodable task is listed in its place"
    );
    assert_eq!(page.total, 4);
    let error: Result<_, TaskStoreError> = queue.find(ids[1]).await;
    assert!(
        matches!(error, Err(TaskStoreError::CorruptRow { .. })),
        "{error:?}"
    );
    tasks.close().await;
}

/// A page asked for more than the 1,000-task ceiling reports the size it used, not the size asked
/// for.
async fn a_page_reports_the_size_it_used(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    let page = queue
        .list(
            &TaskFilter::default(),
            PageLimit::new(1_001, u64::MAX),
            None,
        )
        .await
        .expect("list");
    assert_eq!(page.limit, 1_000);
    tasks.close().await;
}

/// A purge deletes only the finished tasks its filter names: by kind and subject, and by status
/// among the finished ones; a filter naming only live statuses deletes nothing, and the default
/// filter deletes every finished task.
#[expect(
    clippy::too_many_lines,
    reason = "test code: one scenario reads top to bottom"
)]
async fn purges_take_the_list_filter(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    let mut ids = Vec::new();
    for (kind, subject) in [
        ("render", "user:1"),
        ("render", "user:2"),
        ("thumbnail", "user:1"),
    ] {
        ids.push(
            tasks
                .enqueue(
                    at(0),
                    super::super::enqueue::NewTaskRow {
                        subject: Some(subject),
                        ..task(kind)
                    },
                )
                .await
                .row
                .id,
        );
    }
    // Each is canceled: requested, then claimed and finished as a consumer does.
    tasks.at(at(1));
    for id in &ids {
        let id = *id;
        let requested = with_transaction(&tasks.db, async |txn| queue.cancel_in(txn, id).await)
            .await
            .expect("cancel");
        assert!(
            matches!(requested, CancelOutcome::Requested(_)),
            "{requested:?}"
        );
    }
    for kind in ["render", "render", "thumbnail"] {
        let claimed = claim_cancellation_one(&tasks, at(1), kind).await;
        let acknowledge = TaskChange::AcknowledgeCancel {
            token: claimed.state.token,
        };
        tasks
            .at(at(1))
            .apply(&NAMESPACE, claimed.row.id, &acknowledge)
            .await
            .expect("acknowledge");
    }
    let live = tasks.enqueue(at(1), task("render")).await.row.id;
    tasks.at(at(100));
    let left = async || {
        let page = queue
            .list(&TaskFilter::default(), PageLimit::new(10, u64::MAX), None)
            .await
            .expect("list");
        entry_ids(&page.items)
    };
    let purge = async |filter: TaskFilter<'_>, before: chrono::DateTime<chrono::Utc>| {
        queue
            .purge_finished_before(&filter, before, 10)
            .await
            .expect("purge")
    };
    let before = at(101);
    for live in [
        TaskStatus::Pending,
        TaskStatus::Processing,
        TaskStatus::Canceling,
        TaskStatus::Retry,
    ] {
        let error = queue
            .purge_finished_before(
                &TaskFilter {
                    statuses: &[TaskStatus::Canceled, live],
                    ..TaskFilter::default()
                },
                before,
                10,
            )
            .await
            .expect_err("a live status is refused");
        assert!(
            matches!(error, TaskStoreError::NonFinishedPurgeStatus { status } if status == live),
            "{error:?}"
        );
    }
    let nothing = purge(
        TaskFilter {
            kind: TaskKindFilter::Nothing,
            ..TaskFilter::default()
        },
        before,
    )
    .await;
    assert_eq!(nothing, 0, "a filter matching no kind purges nothing");
    let succeeded = purge(
        TaskFilter {
            statuses: &[TaskStatus::Succeeded],
            ..TaskFilter::default()
        },
        before,
    )
    .await;
    assert_eq!(succeeded, 0, "every finished task was canceled");
    let future = purge(TaskFilter::default(), at(0)).await;
    assert_eq!(future, 0, "nothing finished before the cutoff");
    let renders_of_one = purge(
        TaskFilter {
            kind: TaskKindFilter::Only(Compress::KIND),
            subject: Some("user:1"),
            statuses: &[TaskStatus::Canceled],
        },
        before,
    )
    .await;
    assert_eq!(renders_of_one, 1);
    assert_eq!(left().await, [Ok(live), Ok(ids[2]), Ok(ids[1])]);
    assert_eq!(purge(TaskFilter::default(), before).await, 2);
    assert_eq!(left().await, [Ok(live)], "a live task is never purged");
    tasks.close().await;
}

/// `count` (#831) is the total `list` reports for the same filter: for every task, each status,
/// each kind and a status with a kind, over tasks in every status; another namespace's tasks are
/// not counted.
async fn counts_match_the_list_totals(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    tasks_in_every_status(&tasks).await;

    counted(&queue, TaskFilter::default(), 8).await;
    for status in TaskStatus::ALL {
        let expected = if status == TaskStatus::Pending { 2 } else { 1 };
        counted(
            &queue,
            TaskFilter {
                statuses: &[status],
                ..TaskFilter::default()
            },
            expected,
        )
        .await;
    }
    counted(
        &queue,
        TaskFilter {
            kind: TaskKindFilter::Only(Compress::KIND),
            ..TaskFilter::default()
        },
        7,
    )
    .await;
    counted(
        &queue,
        TaskFilter {
            kind: TaskKindFilter::Only(Thumbnail::KIND),
            ..TaskFilter::default()
        },
        1,
    )
    .await;
    counted(
        &queue,
        TaskFilter {
            kind: TaskKindFilter::Only(Compress::KIND),
            statuses: &[TaskStatus::Pending, TaskStatus::Processing],
            subject: None,
        },
        2,
    )
    .await;
    let other = TaskQueue::new(tasks.store.clone(), OTHER_NAMESPACE);
    assert_eq!(other.count(&TaskFilter::default()).await.expect("count"), 1);
    tasks.close().await;
}

/// `count` and `list`'s total for `filter`, both `expected`.
async fn counted(queue: &TaskQueue, filter: TaskFilter<'_>, expected: u64) {
    let counted = queue.count(&filter).await.expect("count");
    let listed = queue
        .list(&filter, PageLimit::new(1, u64::MAX), None)
        .await
        .expect("list")
        .total;
    assert_eq!((counted, listed), (expected, expected), "{filter:?}");
}

/// Eight tasks of the namespace: a render task in each status (two `Pending`, one a thumbnail
/// task), and one render task of another namespace.
async fn tasks_in_every_status(tasks: &Tasks) {
    use crate::queue::store::apply::ProgressWrite;

    // One render task in each held or finished status but `Canceled`, each claimed before the
    // next is queued (an automatic failure waits an hour, so no later claim takes it).
    let progress = ProgressWrite::default();
    for (step, status) in [
        TaskStatus::Processing,
        TaskStatus::Succeeded,
        TaskStatus::Retry,
        TaskStatus::Failed,
        TaskStatus::Canceling,
    ]
    .into_iter()
    .enumerate()
    {
        let now = at(i64::try_from(step).expect("step") * 10);
        tasks.enqueue(now, task("render")).await;
        let claimed = claim_one(tasks, now, "render").await;
        let token = claimed.state.token;
        let fail = |class| TaskChange::Fail {
            token,
            class,
            max_attempts: NonZeroU32::new(2).expect("two"),
            retry_delay: Duration::from_hours(1),
            failure: FailureWrite {
                code: "boom",
                message: "it broke",
                steps_json: None,
            },
        };
        let change = match status {
            TaskStatus::Succeeded => TaskChange::Succeed {
                token,
                output_json: "null",
                progress: &progress,
            },
            TaskStatus::Retry => fail(TaskRetryClass::Auto),
            TaskStatus::Failed => fail(TaskRetryClass::Manual),
            TaskStatus::Canceling => TaskChange::RequestCancel,
            TaskStatus::Processing | TaskStatus::Pending | TaskStatus::Canceled => continue,
        };
        tasks
            .at(now)
            .apply(&NAMESPACE, claimed.row.id, &change)
            .await
            .expect("change");
    }
    let canceled = tasks.enqueue(at(60), task("render")).await.row.id;
    tasks
        .at(at(60))
        .cancel(&NAMESPACE, canceled)
        .await
        .expect("cancel");
    tasks.enqueue(at(60), task("render")).await;
    tasks.enqueue(at(60), task("thumbnail")).await;
    tasks.at(at(60));
    with_transaction(&tasks.db, async |txn| {
        tasks
            .store
            .enqueue_in(txn, &OTHER_NAMESPACE, task("render"))
            .await
    })
    .await
    .expect("another namespace's task");
}
