//! The columns of one run: what each transition writes besides the lifecycle state, in the same
//! statement.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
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
    text_and_json_fit_every_backend(backend).await;
    json_over_the_limit_is_refused_before_a_task_is_queued(backend).await;
    json_over_the_limit_is_refused_before_a_run_writes(backend).await;
    a_manual_retry_over_the_limit_is_refused(backend).await;
    a_refused_change_takes_no_lock(backend).await;
    a_reclaim_clears_the_last_workers_text(backend).await;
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

fn fail(
    token: crate::ProcessingToken,
    class: TaskRetryClass,
    failure: FailureWrite<'_>,
) -> TaskChange<'_> {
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

/// NUL in operator text is stored as U+FFFD (`PostgreSQL` refuses it in text), and JSON over a
/// `MySQL` `text` (64 KiB) is stored whole (`mediumtext`).
async fn text_and_json_fit_every_backend(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    let progress = ProgressWrite {
        current: 1,
        total: 2,
        text: Some("copy\0ing".to_owned()),
        ..ProgressWrite::default()
    };
    let row = write(
        &tasks,
        at(2),
        claimed.row.id,
        &TaskChange::Progress {
            token: claimed.state.token,
            lease_ttl: LEASE,
            progress: &progress,
        },
    )
    .await;
    assert_eq!(row.status_text.as_deref(), Some("copy\u{FFFD}ing"));
    let large = format!(r#"{{"blob":"{}"}}"#, "x".repeat(100 * 1024));
    let done = ProgressWrite {
        steps_json: Some(large.clone()),
        state_json: Some(large.clone()),
        ..ProgressWrite::default()
    };
    let row = write(
        &tasks,
        at(3),
        claimed.row.id,
        &TaskChange::Succeed {
            token: claimed.state.token,
            output_json: &large,
            progress: &done,
        },
    )
    .await;
    assert_eq!(row.result_json.as_deref().map(str::len), Some(large.len()));
    assert_eq!(row.steps_json.as_deref().map(str::len), Some(large.len()));

    tasks.enqueue(at(4), task("render")).await;
    let failing = claim_one(&tasks, at(5), "render").await;
    let row = write(
        &tasks,
        at(6),
        failing.row.id,
        &fail(
            failing.state.token,
            TaskRetryClass::Never,
            FailureWrite {
                code: "bad\0code",
                message: "nul\0inside",
                steps_json: None,
            },
        ),
    )
    .await;
    assert_eq!(row.last_error.as_deref(), Some("nul\u{FFFD}inside"));
    assert_eq!(row.error_code.as_deref(), Some("bad\u{FFFD}code"));
    tasks.close().await;
}

const JSON_LIMIT: usize = 4 * 1024 * 1024;

/// Whether `error` refuses `expected` as over the JSON limit.
fn too_large(
    error: &crate::queue::store::TaskStoreError,
    expected: crate::queue::store::TaskField,
) -> bool {
    use crate::queue::store::{TaskFieldProblem, TaskStoreError};

    matches!(
        error,
        TaskStoreError::InvalidEntry {
            field,
            problem: TaskFieldProblem::TooLarge { max_bytes: 4_194_304 },
        } if *field == expected
    )
}

/// A payload or steps over 4 MiB is refused as `TooLarge` before any statement: nothing is
/// queued.
async fn json_over_the_limit_is_refused_before_a_task_is_queued(backend: Backend) {
    use crate::queue::store::TaskField;

    let tasks = Tasks::open(backend).await;
    let over = "x".repeat(JSON_LIMIT + 1);
    let store = tasks.at(at(0));
    let error = aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
        store
            .enqueue_in(
                txn,
                &NAMESPACE,
                NewTaskRow {
                    payload_json: over.clone(),
                    ..task("render")
                },
            )
            .await
    })
    .await
    .expect_err("too large");
    assert!(too_large(&error, TaskField::Payload), "{error:?}");

    let store = tasks.at(at(5));
    let error = aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
        store
            .enqueue_in(
                txn,
                &NAMESPACE,
                NewTaskRow {
                    steps_json: Some(over.clone()),
                    ..task("render")
                },
            )
            .await
    })
    .await
    .expect_err("too large");
    assert!(
        too_large(&error, TaskField::Steps),
        "enqueue steps: {error:?}"
    );
    let error = tasks
        .store
        .ensure(
            &NAMESPACE,
            NewTaskRow {
                target: Some("t"),
                payload_json: over.clone(),
                ..task("render")
            },
        )
        .await
        .expect_err("too large");
    assert!(
        too_large(&error, TaskField::Payload),
        "ensure payload: {error:?}"
    );
    assert_eq!(
        sea_orm::PaginatorTrait::count(Entity::find(), &tasks.db)
            .await
            .expect("count"),
        0,
        "nothing was queued"
    );
    tasks.close().await;
}

/// An output, saved state or steps over 4 MiB is refused as `TooLarge` before any statement:
/// the task is unchanged.
async fn json_over_the_limit_is_refused_before_a_run_writes(backend: Backend) {
    use crate::queue::store::TaskField;

    let tasks = Tasks::open(backend).await;
    let over = "x".repeat(JSON_LIMIT + 1);
    tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    let before = tasks.row(claimed.row.id).await;
    let error = tasks
        .at(at(2))
        .apply(
            &NAMESPACE,
            claimed.row.id,
            &TaskChange::Succeed {
                token: claimed.state.token,
                output_json: &over,
                progress: &ProgressWrite::default(),
            },
        )
        .await
        .expect_err("too large");
    assert!(too_large(&error, TaskField::Output), "{error:?}");
    let steps = ProgressWrite {
        steps_json: Some(over.clone()),
        ..ProgressWrite::default()
    };
    let error = tasks
        .at(at(2))
        .apply(
            &NAMESPACE,
            claimed.row.id,
            &TaskChange::Progress {
                token: claimed.state.token,
                lease_ttl: LEASE,
                progress: &steps,
            },
        )
        .await
        .expect_err("too large");
    assert!(too_large(&error, TaskField::Steps), "{error:?}");
    let state = ProgressWrite {
        state_json: Some(over.clone()),
        ..ProgressWrite::default()
    };
    let error = tasks
        .at(at(2))
        .apply(
            &NAMESPACE,
            claimed.row.id,
            &TaskChange::Progress {
                token: claimed.state.token,
                lease_ttl: LEASE,
                progress: &state,
            },
        )
        .await
        .expect_err("too large");
    assert!(too_large(&error, TaskField::State), "{error:?}");
    let error = tasks
        .at(at(2))
        .apply(
            &NAMESPACE,
            claimed.row.id,
            &fail(
                claimed.state.token,
                TaskRetryClass::Manual,
                FailureWrite {
                    code: "x",
                    message: "x",
                    steps_json: Some(&over),
                },
            ),
        )
        .await
        .expect_err("too large");
    assert!(too_large(&error, TaskField::Steps), "fail steps: {error:?}");
    assert_eq!(
        tasks.row(claimed.row.id).await,
        before,
        "nothing was written"
    );
    tasks.close().await;
}

/// A manual retry's initial steps over 4 MiB are refused as `TooLarge` before any statement: the
/// failed task is unchanged.
async fn a_manual_retry_over_the_limit_is_refused(backend: Backend) {
    use crate::queue::store::TaskField;

    let tasks = Tasks::open(backend).await;
    let over = "x".repeat(JSON_LIMIT + 1);
    tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    write(
        &tasks,
        at(3),
        claimed.row.id,
        &fail(
            claimed.state.token,
            TaskRetryClass::Manual,
            FailureWrite {
                code: "x",
                message: "x",
                steps_json: None,
            },
        ),
    )
    .await;
    let failed = tasks.row(claimed.row.id).await;
    let error = tasks
        .at(at(4))
        .apply(
            &NAMESPACE,
            claimed.row.id,
            &TaskChange::ManualRetry {
                steps_json: Some(&over),
            },
        )
        .await
        .expect_err("too large");
    assert!(
        too_large(&error, TaskField::Steps),
        "retry steps: {error:?}"
    );
    assert_eq!(
        tasks.row(claimed.row.id).await,
        failed,
        "nothing was written"
    );
    tasks.close().await;
}

/// A refused change is refused before its transaction begins: on `SQLite`, while another
/// connection holds the writer lock, the refusal comes at once instead of after the lock's wait.
async fn a_refused_change_takes_no_lock(backend: Backend) {
    use aster_forge_db::ExecuteSql as _;
    use sea_orm::{ConnectOptions, Database};

    if !matches!(backend, Backend::Sqlite) {
        return;
    }
    let tasks = Tasks::open(backend).await;
    tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    let mut options = ConnectOptions::new(tasks.database.url());
    options.max_connections(1).min_connections(1);
    let holder = Database::connect(options).await.expect("second connection");
    holder
        .execute_sql("BEGIN IMMEDIATE")
        .await
        .expect("the writer lock");
    let over = "x".repeat(4 * 1024 * 1024 + 1);
    let change = TaskChange::Succeed {
        token: claimed.state.token,
        output_json: &over,
        progress: &ProgressWrite::default(),
    };
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tasks.at(at(2)).apply(&NAMESPACE, claimed.row.id, &change),
    )
    .await
    .expect("refused without waiting for the writer lock");
    assert!(refused.is_err(), "{refused:?}");
    holder.execute_sql("ROLLBACK").await.expect("release");
    holder.close().await.expect("close");
    tasks.close().await;
}

/// A consumer that reclaims a task whose worker vanished clears the progress text that worker
/// left, as a release would have.
async fn a_reclaim_clears_the_last_workers_text(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let first = running(&tasks).await;
    assert_eq!(
        tasks.row(first.row.id).await.status_text.as_deref(),
        Some("copying")
    );
    let reclaimed = claim_one(&tasks, at(100), "render").await;
    assert_eq!(reclaimed.row.id, first.row.id);
    assert_eq!(reclaimed.row.status_text, None);
    assert_eq!(tasks.row(first.row.id).await, reclaimed.row);
    tasks.close().await;
}
