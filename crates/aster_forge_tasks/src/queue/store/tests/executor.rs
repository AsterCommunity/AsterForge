//! Every event through the executor: what it writes, what it refuses, and the fence.

#![expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use std::num::NonZeroU32;
use std::time::Duration;

use super::enqueue::{claim_cancellation_one, claim_one};
use super::*;
use crate::queue::store::apply::{Applied, FailureWrite, ProgressWrite, TaskChange, TaskFence};
use crate::queue::store::claim::LaneClaim;
use crate::{
    LeaseTtl, ProcessingToken, TaskEffects, TaskFailureRetry, TaskLeaseEffect, TaskNotify,
    TaskOutcome, TaskPhase, TaskRefusal, TaskRetryClass,
};

const LEASE: LeaseTtl = LeaseTtl::secs::<60>();

pub(super) async fn contract(backend: Backend) {
    a_worker_renews_records_progress_and_succeeds(backend).await;
    failures_retry_within_the_budget_then_fail(backend).await;
    an_operator_retries_a_manual_failure_only(backend).await;
    a_release_requeues_without_an_attempt(backend).await;
    cancellation_is_never_lost(backend).await;
    a_stale_token_changes_nothing(backend).await;
    the_fence_holds_only_for_the_current_claim(backend).await;
    another_namespace_is_missing(backend).await;
}

async fn written(
    tasks: &Tasks,
    now: DateTime<Utc>,
    id: i64,
    change: &TaskChange<'_>,
) -> (StoredTask, TaskEffects) {
    match tasks
        .at(now)
        .apply(&NAMESPACE, id, change)
        .await
        .expect("apply")
    {
        Applied::Written { task, effects } => {
            assert_eq!(
                tasks.row(id).await,
                task.row,
                "the returned row is the stored one"
            );
            (task, effects)
        }
        other => panic!("{change:?}: {other:?}"),
    }
}

async fn refused(
    tasks: &Tasks,
    now: DateTime<Utc>,
    id: i64,
    change: &TaskChange<'_>,
) -> TaskRefusal {
    let before = tasks.row(id).await;
    let applied = tasks
        .at(now)
        .apply(&NAMESPACE, id, change)
        .await
        .expect("apply");
    assert_eq!(tasks.row(id).await, before, "a refusal writes nothing");
    match applied {
        Applied::Refused { task, refusal } => {
            assert_eq!(task.row, before);
            refusal
        }
        other => panic!("{change:?}: {other:?}"),
    }
}

/// A claim takes the lease (token + 1, the instance, the start), a heartbeat and progress renew
/// it, progress records its fields, and a success ends the lease with the output.
async fn a_worker_renews_records_progress_and_succeeds(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(10), "render").await;
    assert_eq!(claimed.row.id, queued.row.id);
    assert_eq!(claimed.state.token, ProcessingToken::new(1));
    assert_eq!(
        claimed.state.phase,
        TaskPhase::Processing {
            lease_expires_at: at(70)
        }
    );
    assert_eq!(claimed.row.claimed_by.as_deref(), Some(instance().as_str()));
    assert_eq!(claimed.row.started_at, Some(at(10)));
    assert_eq!(claimed.row.processing_started_at, Some(at(10)));
    assert_eq!(tasks.row(queued.row.id).await, claimed.row);
    let token = claimed.state.token;

    let (beat, effects) = written(
        &tasks,
        at(20),
        queued.row.id,
        &TaskChange::Heartbeat {
            token,
            lease_ttl: LEASE,
        },
    )
    .await;
    assert_eq!(
        beat.state.phase,
        TaskPhase::Processing {
            lease_expires_at: at(80)
        }
    );
    assert_eq!(beat.row.last_heartbeat_at, Some(at(20)));
    assert_eq!(effects.lease, TaskLeaseEffect::Renewed);

    let progress = ProgressWrite {
        current: 3,
        total: 9,
        text: Some("t".repeat(300)),
        steps_json: Some(r#"[{"key":"a"}]"#.to_owned()),
        state_json: Some(r#"{"cursor":3}"#.to_owned()),
        display_name: Some("Renamed".to_owned()),
    };
    let (moved, _) = written(
        &tasks,
        at(30),
        queued.row.id,
        &TaskChange::Progress {
            token,
            lease_ttl: LEASE,
            progress: &progress,
        },
    )
    .await;
    assert_eq!(
        moved.state.phase,
        TaskPhase::Processing {
            lease_expires_at: at(90)
        }
    );
    assert_eq!(
        (moved.row.progress_current, moved.row.progress_total),
        (3, 9)
    );
    assert_eq!(
        moved
            .row
            .status_text
            .as_deref()
            .map(|text| text.chars().count()),
        Some(255)
    );
    assert_eq!(moved.row.steps_json, progress.steps_json);
    assert_eq!(moved.row.state_json, progress.state_json);
    assert_eq!(moved.row.display_name, "Renamed");

    // Progress without new steps, state or name keeps them.
    let quiet = ProgressWrite {
        current: 4,
        total: 9,
        ..ProgressWrite::default()
    };
    let (kept, _) = written(
        &tasks,
        at(31),
        queued.row.id,
        &TaskChange::Progress {
            token,
            lease_ttl: LEASE,
            progress: &quiet,
        },
    )
    .await;
    assert_eq!(kept.row.steps_json, progress.steps_json);
    assert_eq!(kept.row.state_json, progress.state_json);
    assert_eq!(kept.row.display_name, "Renamed");
    assert_eq!(kept.row.status_text, None);

    let (done, effects) = written(
        &tasks,
        at(40),
        queued.row.id,
        &TaskChange::Succeed {
            token,
            output_json: r#"{"ok":true}"#,
            progress: &ProgressWrite::default(),
        },
    )
    .await;
    assert_eq!(
        done.state.phase,
        TaskPhase::Succeeded {
            finished_at: at(40)
        }
    );
    assert_eq!(done.row.result_json.as_deref(), Some(r#"{"ok":true}"#));
    assert_eq!(done.row.lease_expires_at, None);
    assert_eq!(
        effects,
        TaskEffects {
            lease: TaskLeaseEffect::Ended,
            notify: TaskNotify::Nobody,
            outcome: Some(TaskOutcome::Succeeded),
            quarantine: crate::TaskQuarantine::No,
        }
    );
    assert_eq!(done.state.attempts, 0, "a success counts no failure");
    tasks.close().await;
}

/// An automatic failure below the budget is retried after the delay, its attempt counted and its
/// error recorded; the attempt that exhausts the budget fails for good, retryable by hand.
async fn failures_retry_within_the_budget_then_fail(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let budget = NonZeroU32::new(2).expect("two");
    let long_code = "c".repeat(80);
    let fail = |token| TaskChange::Fail {
        token,
        class: TaskRetryClass::Auto,
        max_attempts: budget,
        retry_delay: Duration::from_secs(15),
        failure: FailureWrite {
            code: &long_code,
            message: "network down",
            steps_json: None,
        },
    };
    let first = claim_one(&tasks, at(1), "render").await;
    let (retry, effects) = written(&tasks, at(2), queued.row.id, &fail(first.state.token)).await;
    assert_eq!(retry.state.phase, TaskPhase::Retry { due: at(17) });
    assert_eq!(retry.state.attempts, 1);
    assert_eq!(retry.row.next_run_at, at(17));
    assert_eq!(
        retry.row.error_code.as_deref().map(str::len),
        Some(64),
        "the code is cut to its column"
    );
    assert_eq!(retry.row.last_error.as_deref(), Some("network down"));
    assert_eq!(effects.notify, TaskNotify::Consumers);
    assert_eq!(effects.outcome, None);

    let none = tasks
        .at(at(16))
        .claim(&lane(&["render"], 5, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(none.is_empty(), "not due before the delay: {none:?}");
    let second = claim_one(&tasks, at(17), "render").await;
    assert_eq!(second.state.token, ProcessingToken::new(2));
    let (failed, effects) = written(&tasks, at(18), queued.row.id, &fail(second.state.token)).await;
    assert_eq!(
        failed.state.phase,
        TaskPhase::Failed {
            finished_at: at(18),
            retry: TaskFailureRetry::Manual
        }
    );
    assert_eq!(failed.state.attempts, 2);
    assert_eq!(failed.row.failure_retry.as_deref(), Some("manual"));
    assert_eq!(effects.outcome, Some(TaskOutcome::Failed));
    tasks.close().await;
}

/// A manual failure is queued again with its attempts and error reset; a permanent one and an
/// unfinished one refuse.
async fn an_operator_retries_a_manual_failure_only(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    for (class, retry) in [
        (TaskRetryClass::Manual, TaskFailureRetry::Manual),
        (TaskRetryClass::Never, TaskFailureRetry::Never),
    ] {
        let queued = tasks.enqueue(at(0), task("render")).await;
        assert_eq!(
            refused(&tasks, at(0), queued.row.id, &TaskChange::ManualRetry).await,
            TaskRefusal::NotFailed
        );
        let claimed = claim_one(&tasks, at(1), "render").await;
        let (failed, _) = written(
            &tasks,
            at(2),
            queued.row.id,
            &TaskChange::Fail {
                token: claimed.state.token,
                class,
                max_attempts: NonZeroU32::new(5).expect("five"),
                retry_delay: Duration::ZERO,
                failure: FailureWrite {
                    code: "bad",
                    message: "bad input",
                    steps_json: None,
                },
            },
        )
        .await;
        assert_eq!(
            failed.state.phase,
            TaskPhase::Failed {
                finished_at: at(2),
                retry
            }
        );
        if retry == TaskFailureRetry::Never {
            assert_eq!(
                refused(&tasks, at(3), queued.row.id, &TaskChange::ManualRetry).await,
                TaskRefusal::NotRetryable
            );
            continue;
        }
        let (again, effects) =
            written(&tasks, at(3), queued.row.id, &TaskChange::ManualRetry).await;
        assert_eq!(again.state.phase, TaskPhase::Pending { due: at(3) });
        assert_eq!(again.state.attempts, 0);
        assert_eq!(
            again.state.token, claimed.state.token,
            "only a claim changes the token"
        );
        assert_eq!(
            (
                again.row.error_code,
                again.row.last_error,
                again.row.finished_at,
                again.row.failure_retry
            ),
            (None, None, None, None)
        );
        assert_eq!(effects.notify, TaskNotify::Consumers);
        let reclaimed = claim_one(&tasks, at(4), "render").await;
        assert_eq!(reclaimed.row.id, queued.row.id);
        assert_eq!(
            reclaimed.row.started_at,
            Some(at(4)),
            "a retried task starts a new run"
        );
        written(
            &tasks,
            at(5),
            queued.row.id,
            &TaskChange::Succeed {
                token: reclaimed.state.token,
                output_json: "{}",
                progress: &ProgressWrite::default(),
            },
        )
        .await;
    }
    tasks.close().await;
}

/// A release requeues the task due now with its attempts unchanged; the next claim takes it.
async fn a_release_requeues_without_an_attempt(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    let (released, effects) = written(
        &tasks,
        at(2),
        queued.row.id,
        &TaskChange::Release {
            token: claimed.state.token,
        },
    )
    .await;
    assert_eq!(released.state.phase, TaskPhase::Retry { due: at(2) });
    assert_eq!(released.state.attempts, 0);
    assert_eq!(released.row.lease_expires_at, None);
    assert_eq!(
        effects,
        TaskEffects {
            lease: TaskLeaseEffect::Ended,
            notify: TaskNotify::Consumers,
            outcome: None,
            quarantine: crate::TaskQuarantine::No,
        }
    );
    assert_eq!(
        claim_one(&tasks, at(2), "render").await.state.token,
        ProcessingToken::new(2)
    );
    tasks.close().await;
}

/// A queued task's cancellation is requested and claimable at once (a consumer finishes it); a
/// held one is marked, its worker's outcomes are refused until it acknowledges, and a reclaim
/// keeps the request.
async fn cancellation_is_never_lost(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let (requested, effects) =
        written(&tasks, at(1), queued.row.id, &TaskChange::RequestCancel).await;
    assert_eq!(
        requested.state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(1)
        }
    );
    assert_eq!(effects.outcome, None);
    assert_eq!(effects.notify, TaskNotify::Consumers);
    assert_eq!(
        refused(&tasks, at(2), queued.row.id, &TaskChange::RequestCancel).await,
        TaskRefusal::AlreadyRequested
    );
    let finisher = claim_cancellation_one(&tasks, at(2), "render").await;
    assert_eq!(
        (finisher.row.id, finisher.state.phase),
        (
            queued.row.id,
            TaskPhase::Canceling {
                lease_expires_at: at(62)
            }
        ),
        "a consumer claims it to finish the cancellation"
    );
    let (canceled, effects) = written(
        &tasks,
        at(2),
        queued.row.id,
        &TaskChange::AcknowledgeCancel {
            token: finisher.state.token,
        },
    )
    .await;
    assert_eq!(
        canceled.state.phase,
        TaskPhase::Canceled { finished_at: at(2) }
    );
    assert_eq!(effects.outcome, Some(TaskOutcome::Canceled));

    let held = tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    let token = claimed.state.token;
    let (canceling, effects) =
        written(&tasks, at(2), held.row.id, &TaskChange::RequestCancel).await;
    assert_eq!(
        canceling.state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(61)
        },
        "the lease stays"
    );
    assert_eq!(effects.outcome, None);
    // A handler that has not stopped yet keeps its lease; it records nothing else.
    let (renewed, _) = written(
        &tasks,
        at(3),
        held.row.id,
        &TaskChange::Heartbeat {
            token,
            lease_ttl: LEASE,
        },
    )
    .await;
    assert_eq!(
        renewed.state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(63)
        }
    );
    let quiet = ProgressWrite::default();
    for change in [
        TaskChange::Progress {
            token,
            lease_ttl: LEASE,
            progress: &quiet,
        },
        TaskChange::Succeed {
            token,
            output_json: "{}",
            progress: &ProgressWrite::default(),
        },
        TaskChange::Release { token },
        TaskChange::Fail {
            token,
            class: TaskRetryClass::Auto,
            max_attempts: NonZeroU32::MAX,
            retry_delay: Duration::ZERO,
            failure: FailureWrite {
                code: "x",
                message: "x",
                steps_json: None,
            },
        },
    ] {
        assert_eq!(
            refused(&tasks, at(3), held.row.id, &change).await,
            TaskRefusal::CancellationRequested,
            "{change:?}"
        );
    }
    assert_eq!(
        refused(&tasks, at(3), held.row.id, &TaskChange::RequestCancel).await,
        TaskRefusal::AlreadyRequested
    );
    // The worker vanished: another consumer reclaims the task after the lease, still canceling.
    let reclaimed = claim_cancellation_one(&tasks, at(64), "render").await;
    assert_eq!(
        reclaimed.state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(124)
        }
    );
    assert_eq!(
        refused(
            &tasks,
            at(65),
            held.row.id,
            &TaskChange::AcknowledgeCancel { token }
        )
        .await,
        TaskRefusal::Stale,
        "the first worker's claim ended"
    );
    let (acknowledged, effects) = written(
        &tasks,
        at(65),
        held.row.id,
        &TaskChange::AcknowledgeCancel {
            token: reclaimed.state.token,
        },
    )
    .await;
    assert_eq!(
        acknowledged.state.phase,
        TaskPhase::Canceled {
            finished_at: at(65)
        }
    );
    assert_eq!(effects.outcome, Some(TaskOutcome::Canceled));
    tasks.close().await;
}

/// A worker whose claim was taken over writes nothing, whatever it sends.
async fn a_stale_token_changes_nothing(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let first = claim_one(&tasks, at(1), "render").await;
    let second = claim_one(&tasks, at(100), "render").await;
    assert_eq!(second.state.token, first.state.token.next().expect("next"));
    let stale = first.state.token;
    for change in [
        TaskChange::Heartbeat {
            token: stale,
            lease_ttl: LEASE,
        },
        TaskChange::Succeed {
            token: stale,
            output_json: "{}",
            progress: &ProgressWrite::default(),
        },
        TaskChange::Release { token: stale },
        TaskChange::AcknowledgeCancel { token: stale },
    ] {
        assert_eq!(
            refused(&tasks, at(101), queued.row.id, &change).await,
            TaskRefusal::Stale,
            "{change:?}"
        );
    }
    assert_eq!(
        refused(
            &tasks,
            at(101),
            queued.row.id,
            &TaskChange::AcknowledgeCancel {
                token: second.state.token
            }
        )
        .await,
        TaskRefusal::NotRequested
    );
    tasks.close().await;
}

/// The fence passes for the current claim only, while it is processing and its lease has not
/// ended at the clock read under the row lock.
async fn the_fence_holds_only_for_the_current_claim(backend: Backend) {
    static MINE: ReverseDns = NAMESPACE;
    static OTHER: ReverseDns = OTHER_NAMESPACE;
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    let fence = |now, namespace: &'static ReverseDns, token| {
        let store = tasks.at(now);
        let db = &tasks.db;
        async move {
            aster_forge_db::transaction::with_transaction(db, async |txn| {
                store.fence_in(txn, namespace, queued.row.id, token).await
            })
            .await
            .expect("fence")
        }
    };
    let token = claimed.state.token;
    assert_eq!(fence(at(2), &MINE, token).await, TaskFence::Held);
    assert_eq!(
        fence(at(60), &MINE, token).await,
        TaskFence::Held,
        "the lease ends at 61"
    );
    assert_eq!(
        fence(at(61), &MINE, token).await,
        TaskFence::LeaseEnded,
        "a lease that ended no longer fences, though nobody reclaimed the task yet"
    );
    assert_eq!(
        fence(at(2), &MINE, ProcessingToken::new(0)).await,
        TaskFence::Refused(TaskRefusal::Stale)
    );
    assert_eq!(
        fence(at(2), &OTHER, token).await,
        TaskFence::Refused(TaskRefusal::Stale)
    );
    written(&tasks, at(2), queued.row.id, &TaskChange::RequestCancel).await;
    assert_eq!(
        fence(at(3), &MINE, token).await,
        TaskFence::Refused(TaskRefusal::CancellationRequested)
    );
    tasks.close().await;
}

/// A task is reached only through its namespace.
async fn another_namespace_is_missing(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let applied = tasks
        .at(at(1))
        .apply(&OTHER_NAMESPACE, queued.row.id, &TaskChange::RequestCancel)
        .await
        .expect("apply");
    assert_eq!(applied, Applied::Missing);
    assert_eq!(tasks.row(queued.row.id).await, queued.row);
    tasks.close().await;
}

/// A claim of `kinds` on the default lane.
pub(super) fn lane<'a>(kinds: &'a [&'a str], local: u32, cluster: Option<u32>) -> LaneClaim<'a> {
    static LANE_NAMESPACE: ReverseDns = NAMESPACE;
    LaneClaim {
        namespace: &LANE_NAMESPACE,
        lane: "default",
        kinds,
        local,
        cluster: cluster.map(|limit| NonZeroU32::new(limit).expect("a positive quota")),
        lease_ttl: LEASE,
    }
}
