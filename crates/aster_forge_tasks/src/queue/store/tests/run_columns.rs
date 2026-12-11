//! The columns of one run: what each transition writes besides the lifecycle state, in the same
//! statement.

#![expect(
    clippy::too_many_lines,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use std::num::NonZeroU32;
use std::time::Duration;

use super::enqueue::claim_one;
use super::*;
use crate::queue::store::apply::{Applied, FailureWrite, ProgressWrite, TaskChange};
use crate::{LeaseTtl, TaskPhase, TaskRetryClass};

const LEASE: LeaseTtl = LeaseTtl::secs::<60>();

pub(super) async fn contract(backend: Backend) {
    a_success_writes_its_final_progress_and_clears_the_failure(backend).await;
    a_failure_writes_its_steps_and_a_message_cut_to_the_column(backend).await;
    a_release_and_an_acknowledgement_clear_the_run(backend).await;
    a_manual_retry_starts_the_run_over(backend).await;
}

async fn write(tasks: &Tasks, now: DateTime<Utc>, id: i64, change: &TaskChange<'_>) -> Model {
    match tasks
        .at(now)
        .apply(&NAMESPACE, id, change)
        .await
        .expect("apply")
    {
        Applied::Written { task, .. } => {
            let stored = tasks.row(id).await;
            assert_eq!(stored, task.row, "the returned row is the stored one");
            stored
        }
        other => panic!("{change:?}: {other:?}"),
    }
}

/// A worker mid-run: claimed at 1, progress with a text at 2.
async fn running(tasks: &Tasks) -> StoredTask {
    tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(tasks, at(1), "render").await;
    let progress = ProgressWrite {
        current: 1,
        total: 4,
        text: Some("copying".to_owned()),
        ..ProgressWrite::default()
    };
    write(
        tasks,
        at(2),
        claimed.row.id,
        &TaskChange::Progress {
            token: claimed.state.token,
            lease_ttl: LEASE,
            progress: &progress,
        },
    )
    .await;
    claimed
}

fn fail<'a>(
    token: crate::ProcessingToken,
    class: TaskRetryClass,
    failure: FailureWrite<'a>,
) -> TaskChange<'a> {
    TaskChange::Fail {
        token,
        class,
        max_attempts: NonZeroU32::new(3).expect("three"),
        retry_delay: Duration::ZERO,
        failure,
    }
}

/// The success writes the final progress, steps and state with the output, ends the run's claim
/// columns, and clears the failure an earlier attempt left.
async fn a_success_writes_its_final_progress_and_clears_the_failure(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let first = running(&tasks).await;
    let retried = write(
        &tasks,
        at(3),
        first.row.id,
        &fail(
            first.state.token,
            TaskRetryClass::Auto,
            FailureWrite {
                code: "network",
                message: "connection reset",
                steps_json: None,
            },
        ),
    )
    .await;
    assert_eq!(retried.error_code.as_deref(), Some("network"));
    let second = claim_one(&tasks, at(3), "render").await;
    let done = ProgressWrite {
        current: 4,
        total: 4,
        text: Some("done".to_owned()),
        steps_json: Some(r#"[{"key":"copy","status":"succeeded"}]"#.to_owned()),
        state_json: Some(r#"{"copied":4}"#.to_owned()),
        display_name: None,
    };
    let row = write(
        &tasks,
        at(4),
        first.row.id,
        &TaskChange::Succeed {
            token: second.state.token,
            output_json: r#"{"files":4}"#,
            progress: &done,
        },
    )
    .await;
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.result_json.as_deref(), Some(r#"{"files":4}"#));
    assert_eq!((row.progress_current, row.progress_total), (4, 4));
    assert_eq!(row.status_text.as_deref(), Some("done"));
    assert_eq!(row.steps_json, done.steps_json);
    assert_eq!(row.state_json, done.state_json);
    assert_eq!((row.error_code, row.last_error), (None, None));
    assert_eq!(
        (row.processing_started_at, row.last_heartbeat_at),
        (None, None)
    );
    assert_eq!(
        row.claimed_by.as_deref(),
        Some(instance().as_str()),
        "kept for operators"
    );
    assert_eq!(row.started_at, Some(at(1)), "the first start stays");
    tasks.close().await;
}

/// A failure writes the steps with the failed one marked, clears the progress text and the
/// run's claim columns, and keeps at most 65,535 bytes of the message, cut at a character: a
/// message over a `MySQL` `text` is stored, not refused.
async fn a_failure_writes_its_steps_and_a_message_cut_to_the_column(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let claimed = running(&tasks).await;
    // 80,000 bytes of two-byte characters: 32,767 of them fit in 65,535 bytes.
    let message = "é".repeat(40_000);
    let row = write(
        &tasks,
        at(3),
        claimed.row.id,
        &fail(
            claimed.state.token,
            TaskRetryClass::Manual,
            FailureWrite {
                code: "corrupt",
                message: &message,
                steps_json: Some(r#"[{"key":"copy","status":"failed"}]"#),
            },
        ),
    )
    .await;
    assert_eq!(row.status, "failed");
    let stored = row.last_error.expect("the message");
    assert_eq!(stored.len(), 65_534);
    assert!(message.starts_with(&stored));
    assert_eq!(row.error_code.as_deref(), Some("corrupt"));
    assert_eq!(
        row.steps_json.as_deref(),
        Some(r#"[{"key":"copy","status":"failed"}]"#)
    );
    assert_eq!(row.status_text, None);
    assert_eq!(
        (row.processing_started_at, row.last_heartbeat_at),
        (None, None)
    );
    assert_eq!(row.progress_current, 1, "the progress reached stays");
    tasks.close().await;
}

/// A release and an acknowledged cancellation end the run: no claim time, heartbeat or
/// progress text stands.
async fn a_release_and_an_acknowledgement_clear_the_run(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let claimed = running(&tasks).await;
    let released = write(
        &tasks,
        at(3),
        claimed.row.id,
        &TaskChange::Release {
            token: claimed.state.token,
        },
    )
    .await;
    assert_eq!(released.status, "retry");
    assert_eq!(released.status_text, None);
    assert_eq!(
        (released.processing_started_at, released.last_heartbeat_at),
        (None, None)
    );
    assert_eq!(
        released.progress_current, 1,
        "a resumed run keeps its progress"
    );

    let again = claim_one(&tasks, at(3), "render").await;
    write(&tasks, at(4), claimed.row.id, &TaskChange::RequestCancel).await;
    let canceled = write(
        &tasks,
        at(5),
        claimed.row.id,
        &TaskChange::AcknowledgeCancel {
            token: again.state.token,
        },
    )
    .await;
    assert_eq!(canceled.status, "canceled");
    assert_eq!(
        (canceled.processing_started_at, canceled.last_heartbeat_at),
        (None, None)
    );
    tasks.close().await;
}

/// An operator's retry starts the run over: no progress done, start, text, result or failure,
/// and the kind's initial steps when it has steps.
async fn a_manual_retry_starts_the_run_over(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let claimed = running(&tasks).await;
    write(
        &tasks,
        at(3),
        claimed.row.id,
        &fail(
            claimed.state.token,
            TaskRetryClass::Manual,
            FailureWrite {
                code: "corrupt",
                message: "bad input",
                steps_json: Some(r#"[{"key":"copy","status":"failed"}]"#),
            },
        ),
    )
    .await;
    let initial = r#"[{"key":"copy","status":"pending"}]"#;
    let row = write(
        &tasks,
        at(4),
        claimed.row.id,
        &TaskChange::ManualRetry {
            steps_json: Some(initial),
        },
    )
    .await;
    assert_eq!(row.status, "pending");
    assert_eq!(row.next_run_at, at(4));
    assert_eq!(row.progress_current, 0);
    assert_eq!(
        row.progress_total, 4,
        "the total is the kind's, not the run's"
    );
    assert_eq!(row.started_at, None);
    assert_eq!(row.status_text, None);
    assert_eq!(row.result_json, None);
    assert_eq!((row.error_code, row.last_error), (None, None));
    assert_eq!((row.finished_at, row.failure_retry), (None, None));
    assert_eq!(row.steps_json.as_deref(), Some(initial));

    // Without initial steps the steps stay as they were.
    let again = claim_one(&tasks, at(5), "render").await;
    assert_eq!(again.row.started_at, Some(at(5)), "a new run starts");
    write(
        &tasks,
        at(6),
        claimed.row.id,
        &fail(
            again.state.token,
            TaskRetryClass::Manual,
            FailureWrite {
                code: "corrupt",
                message: "bad input",
                steps_json: None,
            },
        ),
    )
    .await;
    let kept = write(
        &tasks,
        at(7),
        claimed.row.id,
        &TaskChange::ManualRetry { steps_json: None },
    )
    .await;
    assert_eq!(kept.steps_json.as_deref(), Some(initial));
    assert!(matches!(
        tasks
            .store
            .find(&NAMESPACE, claimed.row.id)
            .await
            .expect("find")
            .map(|task| task.state.phase),
        Some(TaskPhase::Pending { .. })
    ));
    tasks.close().await;
}
