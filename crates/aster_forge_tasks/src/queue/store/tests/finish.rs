//! A failed finish (the kind's `on_finished_in` rolled its finishing transaction back): one
//! attempt counts and the task waits for its next claim; once the attempts are spent it is set
//! aside for good, and a requested cancellation stays requested.

use std::num::NonZeroU32;
use std::time::Duration;

use super::enqueue::{claim_cancellation_one, claim_one};
use super::executor::lane;
use super::*;
use crate::queue::store::apply::{Applied, FailureWrite, TaskChange};
use crate::queue::store::query::TaskListFilter;
use crate::{ProcessingToken, TaskPhase};

pub(super) async fn contract(backend: Backend) {
    a_failed_finish_waits_then_is_set_aside(backend).await;
    a_failed_cancellation_stays_requested(backend).await;
}

const BUDGET: NonZeroU32 = NonZeroU32::MIN.saturating_add(1);

fn finish_failed(token: ProcessingToken) -> TaskChange<'static> {
    TaskChange::FinishFailed {
        token,
        max_attempts: BUDGET,
        retry_delay: Duration::from_secs(30),
        failure: FailureWrite {
            code: "hook",
            message: "the product's rows did not write",
            steps_json: None,
        },
    }
}

async fn fail_finish(tasks: &Tasks, now: DateTime<Utc>, claimed: &StoredTask) -> StoredTask {
    match tasks
        .at(now)
        .apply(
            &NAMESPACE,
            claimed.row.id,
            &finish_failed(claimed.state.token),
        )
        .await
        .expect("apply")
    {
        Applied::Written { task, .. } => task,
        other @ (Applied::Purged | Applied::Refused { .. } | Applied::Missing) => {
            panic!("{other:?}")
        }
    }
}

/// Below the budget the task is claimable after the delay with the hook's error recorded; at the
/// budget it is set aside: no claim takes it, a purge's recheck leaves it (it decodes), and it
/// stays listed with its mark.
async fn a_failed_finish_waits_then_is_set_aside(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let id = tasks.enqueue(at(0), task("render")).await.row.id;
    let first = claim_one(&tasks, at(1), "render").await;
    let waiting = fail_finish(&tasks, at(2), &first).await;
    assert_eq!(waiting.state.phase, TaskPhase::Retry { due: at(32) });
    assert_eq!(waiting.state.attempts, 1);
    assert_eq!(waiting.row.quarantined_at, None);
    let row = tasks.row(id).await;
    assert_eq!(row.error_code.as_deref(), Some("hook"));
    assert_eq!(row, waiting.row, "the returned row is the stored one");
    assert!(
        tasks
            .at(at(31))
            .claim(&lane(&["render"], 1, None))
            .await
            .expect("claim")
            .into_tasks()
            .is_empty(),
        "not before the delay"
    );

    let second = claim_one(&tasks, at(32), "render").await;
    let set_aside = fail_finish(&tasks, at(33), &second).await;
    assert_eq!(set_aside.state.attempts, 2);
    let row = tasks.row(id).await;
    assert_eq!(row.quarantined_at, Some(at(33)));
    assert_eq!(row.quarantined_for.as_deref(), Some("finish"));
    assert_eq!(row, set_aside.row, "the returned row is the stored one");
    assert!(
        tasks
            .at(at(1_000))
            .claim(&lane(&["render"], 1, None))
            .await
            .expect("claim")
            .into_tasks()
            .is_empty(),
        "a task set aside is never claimed"
    );
    tasks
        .at(at(1_000))
        .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1), 10)
        .await
        .expect("purge");
    assert_eq!(
        tasks.row(id).await.quarantined_at,
        Some(at(33)),
        "the recheck readmits only unreadable rows"
    );
    let listing = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, page(10))
        .await
        .expect("list");
    assert_eq!(
        listing
            .tasks()
            .iter()
            .map(|task| (task.row.id, task.row.quarantined_at))
            .collect::<Vec<_>>(),
        [(id, Some(at(33)))],
        "it stays listed, with its mark"
    );
    tasks.close().await;
}

/// A queued task's cancellation is finished by the next claim; when that finish fails, the task
/// stays `Canceling`, claimable again after the delay, to be finished then.
async fn a_failed_cancellation_stays_requested(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let id = tasks.enqueue(at(0), task("render")).await.row.id;
    let requested = tasks
        .at(at(1))
        .apply(&NAMESPACE, id, &TaskChange::RequestCancel)
        .await
        .expect("cancel");
    assert!(
        matches!(&requested, Applied::Written { task, .. }
            if task.state.phase == TaskPhase::Canceling { lease_expires_at: at(1) }),
        "{requested:?}"
    );
    let claimed = claim_cancellation_one(&tasks, at(1), "render").await;
    assert!(matches!(claimed.state.phase, TaskPhase::Canceling { .. }));
    let waiting = fail_finish(&tasks, at(2), &claimed).await;
    assert_eq!(
        waiting.state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(32)
        }
    );
    let again = claim_cancellation_one(&tasks, at(32), "render").await;
    assert!(
        matches!(again.state.phase, TaskPhase::Canceling { .. }),
        "the next claim finishes the cancellation"
    );
    tasks.close().await;
}
