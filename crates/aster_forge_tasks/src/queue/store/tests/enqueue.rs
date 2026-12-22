//! Enqueue and ensure.

#![expect(
    clippy::large_futures,
    clippy::too_many_lines,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use super::*;
use crate::queue::store::apply::{Applied, FailureWrite, ProgressWrite, TaskChange};
use crate::queue::store::claim::LaneClaim;
use crate::queue::store::query::TaskListFilter;
use crate::queue::store::{TaskField, TaskFieldProblem, TaskStoreError};
use crate::{EnsuredTask, LeaseTtl, TaskPhase, TaskRetryClass, TaskState};
use aster_forge_db::ExecuteSql as _;

pub(super) async fn contract(backend: Backend) {
    a_task_is_pending_and_due_when_queued(backend).await;
    a_dedupe_key_queues_once(backend).await;
    requests_are_checked_before_the_database(backend).await;
    an_enqueue_rolled_back_leaves_nothing(backend).await;
    ensure_follows_the_state_contract(backend).await;
    a_corrupt_latest_row_or_dedupe_holder_fails_until_repaired(backend).await;
}

/// Accepted limit: an ensure reading a corrupt newest task, and an enqueue reading a corrupt
/// dedupe holder, return `CorruptRow` naming the row and never quarantine it; repairing the row
/// makes the next call recover. Claims and purges are the only quarantine writers.
async fn a_corrupt_latest_row_or_dedupe_holder_fails_until_repaired(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let target = NewTaskRow {
        target: Some("file:1"),
        ..task("render")
    };
    let created = tasks.at(at(0)).ensure(&NAMESPACE, target.clone()).await;
    let EnsuredTask::Enqueued(created) = created.expect("ensure") else {
        panic!("first ensure queues")
    };
    let id = created.row.id;
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id = {id}"
        ))
        .await
        .expect("corrupt the latest row");
    let ensured = tasks
        .at(at(1))
        .ensure(&NAMESPACE, target)
        .await
        .expect_err("a corrupt latest row fails the ensure");
    assert!(
        matches!(
            ensured,
            TaskStoreError::CorruptRow {
                id: found,
                column: Some("attempt_count")
            } if found == id
        ),
        "{ensured:?}"
    );
    assert!(
        !tasks.quarantined(id).await,
        "ensure does not quarantine the row"
    );
    let keyed = || NewTaskRow {
        dedupe_key: Some("render:corrupt"),
        ..task("render")
    };
    let held = tasks.enqueue(at(0), keyed()).await;
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id = {}",
            held.row.id
        ))
        .await
        .expect("corrupt the dedupe holder");
    let holder_id = held.row.id;
    let enqueued = aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
        tasks.at(at(2)).enqueue_in(txn, &NAMESPACE, keyed()).await
    })
    .await
    .expect_err("a corrupt holder fails the enqueue");
    assert!(
        matches!(
            enqueued,
            TaskStoreError::CorruptRow {
                id: found,
                column: Some("attempt_count")
            } if found == holder_id
        ),
        "{enqueued:?}"
    );
    assert!(
        !tasks.quarantined(holder_id).await,
        "the dedupe read does not quarantine the holder"
    );

    for id in [id, holder_id] {
        tasks
            .db
            .execute_sql(&format!(
                "UPDATE aster_forge_tasks SET attempt_count = 0 WHERE id = {id}"
            ))
            .await
            .expect("repair the row");
    }
    let recovered = tasks
        .at(at(3))
        .ensure(
            &NAMESPACE,
            NewTaskRow {
                target: Some("file:1"),
                ..task("render")
            },
        )
        .await
        .expect("the repaired latest row decides the ensure");
    assert!(
        matches!(recovered, EnsuredTask::AlreadyActive(ref task) if task.row.id == id),
        "{recovered:?}"
    );
    let recovered = aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
        tasks.at(at(3)).enqueue_in(txn, &NAMESPACE, keyed()).await
    })
    .await
    .expect("the repaired holder is returned");
    assert!(
        matches!(recovered, TaskEnqueueOutcome::Deduplicated(ref task) if task.row.id == holder_id),
        "{recovered:?}"
    );
    tasks.close().await;
}

/// The returned task is the stored row: pending, token 0, no attempts, due at the stamp, every
/// time the clock's reading; the name is cut to its column.
async fn a_task_is_pending_and_due_when_queued(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let long_name = "n".repeat(600);
    let queued = tasks
        .enqueue(
            at(5),
            NewTaskRow {
                display_name: &long_name,
                steps_json: Some("[]".to_owned()),
                subject: Some("user:7"),
                ..task("render")
            },
        )
        .await;
    assert_eq!(queued.state, TaskState::queued(at(5)));
    assert_eq!(queued.row.display_name.chars().count(), 512);
    assert_eq!(queued.row.subject.as_deref(), Some("user:7"));
    assert_eq!(queued.row.steps_json.as_deref(), Some("[]"));
    assert_eq!(queued.row.namespace, NAMESPACE.as_str());
    assert_eq!(
        tasks.row(queued.row.id).await,
        queued.row,
        "no read-back: the returned row equals the stored one"
    );
    tasks.close().await;
}

/// A second enqueue with the same key in the namespace returns the holder and writes nothing;
/// another namespace has its own keys.
async fn a_dedupe_key_queues_once(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let keyed = || NewTaskRow {
        dedupe_key: Some("archive:7"),
        ..task("archive")
    };
    let first = tasks.enqueue(at(0), keyed()).await;
    let store = tasks.at(at(10));
    let second = aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
        store.enqueue_in(txn, &NAMESPACE, keyed()).await
    })
    .await
    .expect("enqueue");
    assert_eq!(second, TaskEnqueueOutcome::Deduplicated(first.clone()));
    let other = aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
        store.enqueue_in(txn, &OTHER_NAMESPACE, keyed()).await
    })
    .await
    .expect("enqueue");
    assert!(
        matches!(&other, TaskEnqueueOutcome::Inserted(task) if task.row.id != first.row.id),
        "{other:?}"
    );
    tasks.close().await;
}

/// Empty names and keys, and keys longer than their column, are refused before any statement.
async fn requests_are_checked_before_the_database(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let long_key = "k".repeat(192);
    let cases = [
        (
            NewTaskRow {
                display_name: " ",
                ..task("render")
            },
            TaskField::DisplayName,
            TaskFieldProblem::Empty,
        ),
        (
            NewTaskRow {
                dedupe_key: Some(""),
                ..task("render")
            },
            TaskField::DedupeKey,
            TaskFieldProblem::Empty,
        ),
        (
            NewTaskRow {
                target: Some(&long_key),
                ..task("render")
            },
            TaskField::Target,
            TaskFieldProblem::TooLong { max_chars: 191 },
        ),
        (
            NewTaskRow {
                subject: Some(&long_key),
                ..task("render")
            },
            TaskField::Subject,
            TaskFieldProblem::TooLong { max_chars: 191 },
        ),
    ];
    for (request, field, problem) in cases {
        let error = aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
            tasks.store.enqueue_in(txn, &NAMESPACE, request).await
        })
        .await
        .expect_err("refused");
        assert!(
            matches!(error, TaskStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem),
            "{error:?}"
        );
    }
    let fits = "k".repeat(191);
    tasks
        .enqueue(
            at(0),
            NewTaskRow {
                dedupe_key: Some(&fits),
                target: Some(&fits),
                subject: Some(&fits),
                ..task("render")
            },
        )
        .await;
    let error = tasks
        .store
        .ensure(&NAMESPACE, task("render"))
        .await
        .expect_err("an ensure needs a target");
    assert!(
        matches!(
            error,
            TaskStoreError::InvalidEntry {
                field: TaskField::Target,
                problem: TaskFieldProblem::Empty
            }
        ),
        "{error:?}"
    );
    tasks.close().await;
}

/// The task exists only if the caller's transaction commits.
async fn an_enqueue_rolled_back_leaves_nothing(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let store = tasks.at(at(0));
    let result: Result<(), TaskStoreError> =
        aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
            store.enqueue_in(txn, &NAMESPACE, task("render")).await?;
            Err(TaskStoreError::CorruptRow {
                id: 0,
                column: Some("the product's own failure"),
            })
        })
        .await;
    assert!(result.is_err());
    let listed = store
        .list(&NAMESPACE, &TaskListFilter::default(), None, page(10))
        .await
        .expect("list")
        .tasks();
    assert!(listed.is_empty(), "{listed:?}");
    tasks.close().await;
}

/// The latest task for the target decides: none queues, an active one is returned, a failed one
/// stops the ensure, a succeeded one is rebuilt; a dedupe key held by a finished task is
/// reported. Targets and kinds are separate.
async fn ensure_follows_the_state_contract(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let preview = |target| NewTaskRow {
        target: Some(target),
        ..task("preview")
    };
    let first = tasks
        .at(at(0))
        .ensure(&NAMESPACE, preview("a"))
        .await
        .expect("ensure");
    let EnsuredTask::Enqueued(first) = first else {
        panic!("{first:?}")
    };
    assert_eq!(first.row.target.as_deref(), Some("a"));
    let again = tasks
        .at(at(1))
        .ensure(&NAMESPACE, preview("a"))
        .await
        .expect("ensure");
    assert_eq!(again, EnsuredTask::AlreadyActive(first.clone()));
    let other_target = tasks
        .at(at(1))
        .ensure(&NAMESPACE, preview("b"))
        .await
        .expect("ensure");
    assert!(matches!(other_target, EnsuredTask::Enqueued(_)));
    let other_kind = tasks
        .at(at(1))
        .ensure(
            &NAMESPACE,
            NewTaskRow {
                target: Some("a"),
                ..task("thumbnail")
            },
        )
        .await
        .expect("ensure");
    assert!(matches!(other_kind, EnsuredTask::Enqueued(_)));

    // Failed for good: the ensure returns it and queues nothing.
    let claimed = claim_one(&tasks, at(2), "preview").await;
    let failed = tasks
        .at(at(3))
        .apply(
            &NAMESPACE,
            claimed.row.id,
            &TaskChange::Fail {
                token: claimed.state.token,
                class: TaskRetryClass::Never,
                max_attempts: std::num::NonZeroU32::MIN,
                retry_delay: std::time::Duration::ZERO,
                failure: FailureWrite {
                    code: "corrupt",
                    message: "the source is corrupt",
                    steps_json: None,
                },
            },
        )
        .await
        .expect("fail");
    let Applied::Written { task: failed, .. } = failed else {
        panic!("{failed:?}")
    };
    assert!(matches!(failed.state.phase, TaskPhase::Failed { .. }));
    let refused = tasks
        .at(at(4))
        .ensure(&NAMESPACE, preview("a"))
        .await
        .expect("ensure");
    assert_eq!(refused, EnsuredTask::PreviouslyFailed(failed));

    // Succeeded: rebuilt as a new task.
    let claimed = claim_one(&tasks, at(5), "preview").await;
    assert_eq!(claimed.row.target.as_deref(), Some("b"));
    let done = tasks
        .at(at(6))
        .apply(
            &NAMESPACE,
            claimed.row.id,
            &TaskChange::Succeed {
                token: claimed.state.token,
                output_json: "{}",
                progress: &ProgressWrite::default(),
            },
        )
        .await
        .expect("succeed");
    assert!(matches!(done, Applied::Written { .. }));
    let rebuilt = tasks
        .at(at(7))
        .ensure(&NAMESPACE, preview("b"))
        .await
        .expect("ensure");
    assert!(
        matches!(&rebuilt, EnsuredTask::Enqueued(task) if task.row.id > claimed.row.id),
        "{rebuilt:?}"
    );

    // A dedupe key still held by the succeeded task is reported, not worked around.
    let keyed = |target| NewTaskRow {
        dedupe_key: Some("preview:c"),
        target: Some(target),
        ..task("keyed")
    };
    let EnsuredTask::Enqueued(holder) = tasks
        .at(at(8))
        .ensure(&NAMESPACE, keyed("c"))
        .await
        .expect("ensure")
    else {
        panic!("queued")
    };
    let claimed = claim_one(&tasks, at(9), "keyed").await;
    tasks
        .at(at(10))
        .apply(
            &NAMESPACE,
            claimed.row.id,
            &TaskChange::Succeed {
                token: claimed.state.token,
                output_json: "{}",
                progress: &ProgressWrite::default(),
            },
        )
        .await
        .expect("succeed");
    let held = tasks
        .at(at(11))
        .ensure(&NAMESPACE, keyed("d"))
        .await
        .expect("ensure");
    assert!(
        matches!(&held, EnsuredTask::DedupeKeyHeld(task) if task.row.id == holder.row.id),
        "{held:?}"
    );
    tasks.close().await;
}

/// Claims the one cancellation of `kind` waiting to be finished at `now`, as the cancellation
/// consumer does.
pub(super) async fn claim_cancellation_one(
    tasks: &Tasks,
    now: DateTime<Utc>,
    kind: &str,
) -> StoredTask {
    let mut claimed = tasks
        .at(now)
        .claim_cancellations(&NAMESPACE, &[kind], 1, LeaseTtl::secs::<60>())
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(claimed.len(), 1, "{claimed:?}");
    claimed.pop().expect("one task")
}

/// Claims the one due task of `kind` at `now`.
pub(super) async fn claim_one(tasks: &Tasks, now: DateTime<Utc>, kind: &str) -> StoredTask {
    let mut claimed = tasks
        .at(now)
        .claim(&LaneClaim {
            namespace: &NAMESPACE,
            lane: "default",
            kinds: &[kind],
            local: 1,
            cluster: None,
            lease_ttl: LeaseTtl::secs::<60>(),
        })
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(claimed.len(), 1, "{claimed:?}");
    claimed.pop().expect("one task")
}
