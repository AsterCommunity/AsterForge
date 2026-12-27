//! The queue handle APIs added for product adoption (#981, #982): in-transaction ensure and
//! reads, `TaskView` accessors, explicit empty-result filters, the instant-bound purge, and the
//! wakeup/test seams.

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_api::PageLimit;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::with_transaction;
use serde::{Deserialize, Serialize};

use super::enqueue::{claim_cancellation_one, claim_one};
use super::*;
use crate::queue::handle::TaskKindFilter;
use crate::queue::store::apply::{FailureWrite, TaskChange};
use crate::{
    EnsuredTask, NewTask, RetryOutcome, TaskFilter, TaskKind, TaskKindName, TaskQueue,
    TaskRetryClass, TaskStatus, TaskStoreError,
};

pub(super) async fn contract(backend: Backend) {
    ensure_in_commits_and_rolls_back_with_the_product_transaction(backend).await;
    in_transaction_reads_see_the_transaction_and_its_filters(backend).await;
    task_view_accessors_follow_the_lifecycle(backend).await;
    purge_finished_before_bounds_the_cutoff_and_refuses_live_statuses(backend).await;
    nothing_kind_filters_match_nothing_everywhere(backend).await;
    #[cfg(feature = "test-support")]
    test_seams_are_public_and_work(backend).await;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WorkPayload {
    unit: u8,
}

struct Work;
impl TaskKind for Work {
    const KIND: TaskKindName = TaskKindName::new("queue_api_work");
    type Payload = WorkPayload;
    type Output = ();
}

fn work(unit: u8) -> NewTask<Work> {
    NewTask::new(format!("Work {unit}"), WorkPayload { unit })
}

fn queue(tasks: &Tasks) -> TaskQueue {
    TaskQueue::new(tasks.store.clone(), NAMESPACE)
}

/// `ensure_in` sees the transaction's own uncommitted tasks and disappears with a rollback; two
/// calls in one transaction keep one live task per target, and two targets enqueue two rows.
async fn ensure_in_commits_and_rolls_back_with_the_product_transaction(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    tasks.at(at(0));

    let committed = with_transaction(&tasks.db, async |txn| {
        let ensured = queue
            .ensure_in(txn, work(1).target("file:1").subject("user:7"))
            .await?;
        let EnsuredTask::Enqueued(view) = &ensured else {
            panic!("expected enqueue, got {ensured:?}");
        };
        let seen = queue.find_in(txn, view.id()).await?;
        assert_eq!(seen.map(|view| view.id()), Some(view.id()));
        Ok::<_, TaskStoreError>(view.id())
    })
    .await
    .expect("commit");
    assert!(queue.find(committed).await.expect("find").is_some());

    let rolled_back = std::sync::Mutex::new(None);
    let failed = with_transaction(&tasks.db, async |txn| {
        let ensured = queue
            .ensure_in(txn, work(2).target("file:2").subject("user:7"))
            .await?;
        let EnsuredTask::Enqueued(view) = &ensured else {
            panic!("expected enqueue, got {ensured:?}");
        };
        *rolled_back.lock().expect("lock") = Some(view.id());
        Err::<(), TaskStoreError>(TaskStoreError::InvalidEntry {
            field: crate::TaskField::DisplayName,
            problem: crate::TaskFieldProblem::Empty,
        })
    })
    .await;
    assert!(failed.is_err());
    let rolled_back = rolled_back.lock().expect("lock").expect("seen");
    assert!(
        queue.find(rolled_back).await.expect("find").is_none(),
        "the rolled-back task did not commit"
    );

    let committed = with_transaction(&tasks.db, async |txn| {
        let first = queue
            .ensure_in(txn, work(4).target("file:1").subject("user:7"))
            .await?;
        assert!(matches!(first, EnsuredTask::AlreadyActive(_)), "{first:?}");
        let second = queue
            .ensure_in(txn, work(5).target("file:5").subject("user:7"))
            .await?;
        assert!(matches!(second, EnsuredTask::Enqueued(_)), "{second:?}");
        Ok::<_, TaskStoreError>(second.into_task().id())
    })
    .await
    .expect("commit");
    assert!(queue.find(committed).await.expect("find").is_some());
    let listed = queue
        .list(&TaskFilter::default(), PageLimit::new(100, u64::MAX), None)
        .await
        .expect("list");
    assert_eq!(listed.total, 2, "{listed:?}");

    let invalid = with_transaction(&tasks.db, async |txn| {
        queue.ensure_in(txn, work(6)).await.map(|_| ())
    })
    .await
    .expect_err("a task without a target is refused");
    assert!(
        matches!(
            invalid,
            TaskStoreError::InvalidEntry {
                field: crate::TaskField::Target,
                ..
            }
        ),
        "{invalid:?}"
    );
    tasks.close().await;
}

/// `find_in` and `matches_in` read inside the caller's transaction, honour every filter field
/// and an explicit empty-result filter, and `matches_in` takes id lists.
#[expect(
    clippy::too_many_lines,
    reason = "test code: one scenario reads top to bottom"
)]
async fn in_transaction_reads_see_the_transaction_and_its_filters(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    tasks.at(at(0));
    let first = queue
        .ensure(work(1).target("file:a").subject("user:1"))
        .await
        .expect("ensure")
        .into_task();
    let second = queue
        .ensure(work(2).target("file:b").subject("user:2"))
        .await
        .expect("ensure")
        .into_task();
    let first_id = first.id();
    let second_id = second.id();

    let work_filter = TaskFilter {
        kind: TaskKindFilter::Only(Work::KIND),
        statuses: &[TaskStatus::Pending],
        subject: Some("user:1"),
    };

    with_transaction(&tasks.db, async |txn| {
        assert!(queue.matches_in(txn, &work_filter, &[]).await?);
        assert!(!queue.matches_in(txn, &work_filter, &[second_id]).await?);
        assert!(queue.matches_in(txn, &work_filter, &[first_id]).await?);
        assert!(
            queue
                .matches_in(txn, &work_filter, &[second_id, first_id])
                .await?
        );
        assert!(
            !queue
                .matches_in(
                    txn,
                    &TaskFilter {
                        statuses: &[TaskStatus::Succeeded],
                        ..work_filter
                    },
                    &[],
                )
                .await?
        );
        assert!(
            !queue
                .matches_in(
                    txn,
                    &TaskFilter {
                        kind: TaskKindFilter::Only(TaskKindName::new("other_kind")),
                        ..work_filter
                    },
                    &[],
                )
                .await?
        );
        assert!(
            !queue
                .matches_in(
                    txn,
                    &TaskFilter {
                        kind: TaskKindFilter::Nothing,
                        ..work_filter
                    },
                    &[],
                )
                .await?
        );
        let added = queue
            .ensure_in(txn, work(3).target("file:c").subject("user:1"))
            .await?;
        let added_id = added.into_task().id();
        assert!(queue.find_in(txn, added_id).await?.is_some());
        assert!(
            queue
                .matches_in(
                    txn,
                    &TaskFilter {
                        kind: TaskKindFilter::Only(Work::KIND),
                        statuses: &[TaskStatus::Pending],
                        subject: Some("user:1"),
                    },
                    &[added_id],
                )
                .await?
        );
        Ok::<_, TaskStoreError>(())
    })
    .await
    .expect("matches");

    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id = {first_id}"
        ))
        .await
        .expect("corrupt");
    let error = with_transaction(&tasks.db, async |txn| queue.find_in(txn, first_id).await)
        .await
        .expect_err("find_in reports an undecodable row");
    assert!(
        matches!(error, TaskStoreError::CorruptRow { id, .. } if id == first_id),
        "{error:?}"
    );
    let exists = with_transaction(&tasks.db, async |txn| {
        queue
            .matches_in(txn, &TaskFilter::default(), &[first_id])
            .await
    })
    .await
    .expect("matches corrupt");
    assert!(exists, "the existence read decodes no row");
    tasks.close().await;
}

/// `TaskView` exposes status, terminality, attempts and lease expiry, and they follow each
/// lifecycle step (queued, claimed, permanently failed, canceled).
async fn task_view_accessors_follow_the_lifecycle(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    tasks.at(at(0));
    let view = queue
        .ensure(work(1).target("file:lifecycle"))
        .await
        .expect("ensure")
        .into_task();
    assert_eq!(view.status(), TaskStatus::Pending);
    assert!(!view.is_terminal());
    assert_eq!(view.attempt_count(), 0);
    assert_eq!(view.lease_expires_at(), None);

    let claimed = claim_one(&tasks, at(1), Work::KIND.as_str()).await;
    let processing = queue
        .find(claimed.row.id)
        .await
        .expect("find")
        .expect("row");
    assert_eq!(processing.status(), TaskStatus::Processing);
    assert!(!processing.is_terminal());
    assert_eq!(
        processing.lease_expires_at(),
        claimed.state.phase.lease_expires_at()
    );
    assert!(processing.lease_expires_at().is_some());
    assert_eq!(processing.attempt_count(), 0);

    let failed = TaskChange::Fail {
        token: claimed.state.token,
        class: TaskRetryClass::Manual,
        max_attempts: NonZeroU32::MIN,
        retry_delay: Duration::ZERO,
        failure: FailureWrite {
            code: "boom",
            message: "it broke",
            steps_json: None,
        },
    };
    tasks
        .at(at(2))
        .apply(&NAMESPACE, claimed.row.id, &failed)
        .await
        .expect("fail");
    let failed_view = queue
        .find(claimed.row.id)
        .await
        .expect("find")
        .expect("row");
    assert_eq!(failed_view.status(), TaskStatus::Failed);
    assert!(failed_view.is_terminal());
    assert_eq!(failed_view.attempt_count(), 1);
    assert_eq!(failed_view.lease_expires_at(), None);

    let canceled = queue
        .ensure(work(2).target("file:cancel"))
        .await
        .expect("ensure")
        .into_task();
    with_transaction(&tasks.db, async |txn| {
        queue.cancel_in(txn, canceled.id()).await.map(|_| ())
    })
    .await
    .expect("cancel");
    let claimed = claim_cancellation_one(&tasks, at(3), Work::KIND.as_str()).await;
    let acknowledge = TaskChange::AcknowledgeCancel {
        token: claimed.state.token,
    };
    tasks
        .at(at(3))
        .apply(&NAMESPACE, claimed.row.id, &acknowledge)
        .await
        .expect("acknowledge");
    let canceled_view = queue.find(canceled.id()).await.expect("find").expect("row");
    assert_eq!(canceled_view.status(), TaskStatus::Canceled);
    assert!(canceled_view.is_terminal());
    let retry = with_transaction(&tasks.db, async |txn| {
        queue.retry_in(txn, canceled.id()).await
    })
    .await
    .expect("retry");
    assert!(matches!(retry, RetryOutcome::NotFailed(_)), "{retry:?}");
    tasks.close().await;
}

/// `purge_finished_before` deletes only tasks finished strictly before the caller's instant,
/// honours `limit` including zero, and refuses live statuses with the typed error.
async fn purge_finished_before_bounds_the_cutoff_and_refuses_live_statuses(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    tasks.at(at(0));
    let live = queue
        .ensure(work(1).target("file:live"))
        .await
        .expect("ensure")
        .into_task()
        .id();
    let finished = queue
        .ensure(work(2).target("file:done"))
        .await
        .expect("ensure")
        .into_task()
        .id();
    with_transaction(&tasks.db, async |txn| {
        queue.cancel_in(txn, finished).await.map(|_| ())
    })
    .await
    .expect("cancel");
    let claimed = claim_cancellation_one(&tasks, at(10), Work::KIND.as_str()).await;
    let acknowledge = TaskChange::AcknowledgeCancel {
        token: claimed.state.token,
    };
    tasks
        .at(at(10))
        .apply(&NAMESPACE, claimed.row.id, &acknowledge)
        .await
        .expect("acknowledge");

    assert_eq!(
        queue
            .purge_finished_before(&TaskFilter::default(), at(10), 10)
            .await
            .expect("purge"),
        0,
        "a task finished exactly at the cutoff is kept"
    );
    assert_eq!(
        queue
            .purge_finished_before(&TaskFilter::default(), at(100), 0)
            .await
            .expect("purge"),
        0,
        "zero limit deletes nothing"
    );
    for live_status in [
        TaskStatus::Pending,
        TaskStatus::Processing,
        TaskStatus::Canceling,
        TaskStatus::Retry,
    ] {
        let error = queue
            .purge_finished_before(
                &TaskFilter {
                    statuses: &[live_status],
                    ..TaskFilter::default()
                },
                at(100),
                10,
            )
            .await
            .expect_err("a live status is refused");
        assert!(
            matches!(error, TaskStoreError::NonFinishedPurgeStatus { status } if status == live_status),
            "{error:?}"
        );
    }
    assert_eq!(
        queue
            .purge_finished_before(
                &TaskFilter {
                    statuses: &[TaskStatus::Canceled],
                    ..TaskFilter::default()
                },
                at(11),
                10,
            )
            .await
            .expect("purge"),
        1
    );
    assert!(queue.find(finished).await.expect("find").is_none());
    assert!(queue.find(live).await.expect("find").is_some());
    tasks.close().await;
}

/// A `TaskKindFilter::Nothing` filter matches nothing in list, count, `matches_in` and purge.
async fn nothing_kind_filters_match_nothing_everywhere(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    tasks.at(at(0));
    let task = queue
        .ensure(work(1).target("file:nothing"))
        .await
        .expect("ensure")
        .into_task();
    let nothing = TaskFilter {
        kind: TaskKindFilter::Nothing,
        ..TaskFilter::default()
    };
    let page = queue
        .list(&nothing, PageLimit::new(5, u64::MAX), None)
        .await
        .expect("list");
    assert_eq!((page.total, page.items.len(), page.limit), (0, 0, 5));
    assert!(page.next_cursor.is_none());
    assert_eq!(queue.count(&nothing).await.expect("count"), 0);
    let matches = with_transaction(&tasks.db, async |txn| {
        queue.matches_in(txn, &nothing, &[]).await
    })
    .await
    .expect("matches");
    assert!(!matches);
    assert_eq!(
        queue
            .purge_finished_before(&nothing, at(1_000), 10)
            .await
            .expect("purge"),
        0
    );
    assert!(queue.find(task.id()).await.expect("find").is_some());
    tasks.close().await;
}

#[cfg(feature = "test-support")]
#[derive(Clone)]
struct Idle(crate::TaskWakeup);

#[cfg(feature = "test-support")]
impl crate::TaskConsumer for Idle {
    type Task = ();
    type Error = std::convert::Infallible;
    fn name(&self) -> &'static str {
        "idle"
    }
    fn concurrency(&self) -> usize {
        1
    }
    fn poll_interval(&self) -> Duration {
        Duration::from_secs(1)
    }
    fn wakeup(&self) -> &crate::TaskWakeup {
        &self.0
    }
    fn claim(
        &self,
        _available: usize,
    ) -> impl std::future::Future<Output = Result<Vec<()>, Self::Error>> + Send {
        std::future::ready(Ok(Vec::new()))
    }
    fn execute(
        &self,
        (): (),
        _cancellation: tokio_util::sync::CancellationToken,
    ) -> impl std::future::Future<Output = Result<crate::TaskDispatchOutcome, Self::Error>> + Send
    {
        std::future::ready(Ok(crate::TaskDispatchOutcome::default()))
    }
    fn release_unstarted(
        &self,
        (): (),
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        std::future::ready(Ok(()))
    }
}

#[cfg(feature = "test-support")]
async fn test_seams_are_public_and_work(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = queue(&tasks);
    tasks.at(at(0));
    let mut observer = queue.wakeup().observe();
    assert!(!observer.take());
    queue.wake();
    assert!(observer.take(), "the accessor is the queue's wakeup");

    let view = queue
        .ensure(work(1).target("file:seams"))
        .await
        .expect("ensure")
        .into_task();
    let temp_root = std::env::temp_dir();
    let token = view.lifecycle().token;
    assert_eq!(
        crate::testing::task_token_temp_dir(&temp_root, view.id(), token),
        crate::task_temp_dir(&temp_root, view.id()).join(token.get().to_string())
    );
    let context = queue.context_for_test(
        &view,
        crate::LeaseTtl::secs::<60>(),
        Duration::from_secs(10),
        temp_root.join("seams-test"),
        tokio_util::sync::CancellationToken::new(),
    );
    assert_eq!(context.task_id(), view.id());
    assert_eq!(context.ensure_active(), Ok(()));

    let status = crate::TaskRuntimeStatus::default();
    assert!(!status.is_running());
    assert!(!status.ready());
    assert!(!crate::TaskRuntimeStatus::unstarted().is_running());

    // The public runner seam returns the report type a product test can name.
    let stop = tokio_util::sync::CancellationToken::new();
    stop.cancel();
    let report: crate::testing::TaskConsumerReport = crate::testing::run_task_consumer(
        Idle(queue.wakeup().clone()),
        stop,
        crate::TaskConsumerConfig::default(),
        crate::TaskRuntimeStatus::unstarted(),
    )
    .await
    .expect("cancelled consumer returns an empty report");
    assert_eq!(report.stats, crate::DispatchStats::default());
    tasks.close().await;
}
