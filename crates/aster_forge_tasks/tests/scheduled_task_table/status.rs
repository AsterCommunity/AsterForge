//! A scheduled task's run status and its events through the public API (#695 §10): what each
//! completion writes, read back with `statuses` and `events`, and what a completion whose claim
//! moved on writes (nothing).

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroU32;

use aster_forge_api::{IdCursor, PageLimit};
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::interleave::Scenario;
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_tasks::{
    ScheduledHealth, ScheduledRunEvent, ScheduledRunOutcome, ScheduledSeverity, ScheduledTaskEvent,
    ScheduledTaskStatus,
};

use super::*;

const INTERVAL: Duration = Duration::from_mins(1);

/// Claims the due firing of [`KEY`] at `at` as `owner` and completes it there with `outcome`.
async fn run(store: &Tasks, at: DateTime<Utc>, runtime: &str, outcome: ScheduledRunOutcome) {
    let claim = store
        .at(at)
        .claim_scheduled_task(request(&owner(runtime)))
        .await
        .expect("claim")
        .expect("due");
    assert_eq!(
        store
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim,
                outcome,
                started_at: at,
                finished_at: at,
                interval: INTERVAL,
            })
            .await
            .expect("complete"),
        FencedWrite::Applied
    );
}

async fn status(store: &Tasks) -> ScheduledTaskStatus {
    let mut statuses = store.statuses(&NAMESPACE).await.expect("statuses");
    assert_eq!(statuses.len(), 1);
    statuses.remove(0)
}

fn worked(summary: &str) -> ScheduledRunOutcome {
    ScheduledRunOutcome::Worked {
        summary: summary.to_owned(),
    }
}

fn failed(text: &str) -> ScheduledRunOutcome {
    ScheduledRunOutcome::Failed {
        code: "storage",
        text: text.to_owned(),
    }
}

fn degraded(text: &str) -> ScheduledRunOutcome {
    ScheduledRunOutcome::Degraded {
        code: "partial",
        text: text.to_owned(),
    }
}

/// Each completion applies the run status transition: the failure columns are set only while
/// the task fails (invariant 7), with the last run's severity (#817), and the events are the
/// edges and the runs that did work, in order, paged newest first with their total.
pub(super) async fn the_run_status_follows_each_completion(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("row");
    let fresh = status(&store).await;
    assert_eq!(fresh.state.health, ScheduledHealth::Healthy);
    assert_eq!(
        (fresh.last_run_at, fresh.state.last_worked_at),
        (None, None)
    );
    assert_eq!(fresh.display_name, "Cleanup");
    assert_eq!(fresh.name, "cleanup");

    // One minute apart: each run's completion makes the next one due.
    let minute = |n: i64| at(n * 60, 0);
    // Multibyte: the cut is by characters, at a character boundary, on every backend.
    let long = "\u{e9}".repeat(600);
    let steps: [(ScheduledRunOutcome, Option<(u32, ScheduledSeverity)>); 8] = [
        (worked("removed 3 rows"), None),
        (ScheduledRunOutcome::Idle, None),
        (failed("first"), Some((1, ScheduledSeverity::Failed))),
        (failed(&long), Some((2, ScheduledSeverity::Failed))),
        (ScheduledRunOutcome::Idle, None),
        // A degraded run starts a failure run; a failed one after it keeps the run going, and
        // the status follows the last run's severity.
        (degraded("partly"), Some((1, ScheduledSeverity::Degraded))),
        (failed("again"), Some((2, ScheduledSeverity::Failed))),
        (worked("removed 1 row"), None),
    ];
    let mut failing_since = None;
    for (step, (outcome, failing)) in steps.into_iter().enumerate() {
        let when = minute(<i64 as TryFrom<usize>>::try_from(step).expect("step"));
        run(&store, when, "runtime-a", outcome.clone()).await;
        let now = status(&store).await;
        assert_eq!(now.last_run_at, Some(when), "step {step}");
        assert_eq!(now.next_run_at, when + INTERVAL, "step {step}");
        if let Some((consecutive, severity)) = failing {
            let since = *failing_since.get_or_insert(when);
            assert_eq!(
                now.state.health,
                ScheduledHealth::Failing {
                    since,
                    consecutive: NonZeroU32::new(consecutive).expect("failing"),
                    severity,
                },
                "step {step}"
            );
            let (ScheduledRunOutcome::Degraded { code, text }
            | ScheduledRunOutcome::Failed { code, text }) = &outcome
            else {
                panic!("step {step} failed");
            };
            assert_eq!(now.last_error_code.as_deref(), Some(*code));
            let stored = now.last_error.expect("set while failing");
            assert_eq!(stored, text.chars().take(512).collect::<String>());
        } else {
            failing_since = None;
            assert_eq!(now.state.health, ScheduledHealth::Healthy, "step {step}");
            assert_eq!(
                (now.last_error_code, now.last_error),
                (None, None),
                "cleared once healthy: step {step}"
            );
        }
    }
    let last = status(&store).await;
    assert_eq!(last.state.last_worked_at, Some(minute(7)));
    assert_eq!(last.last_summary.as_deref(), Some("removed 1 row"));

    events_page_newest_first(&store, minute).await;

    db.close().await.expect("close");
    database.cleanup().await;
}

/// The events of [`the_run_status_follows_each_completion`]'s runs, newest first, in pages.
async fn events_page_newest_first(store: &Tasks, minute: impl Fn(i64) -> DateTime<Utc>) {
    let kinds = |events: &[ScheduledTaskEvent]| {
        events
            .iter()
            .map(|event| (event.kind.clone(), event.finished_at))
            .collect::<Vec<_>>()
    };
    let expected = [
        (
            ScheduledRunEvent::Worked {
                summary: "removed 1 row".to_owned(),
            },
            minute(7),
        ),
        (
            ScheduledRunEvent::Recovered {
                failures: NonZeroU32::new(2).expect("two"),
            },
            minute(7),
        ),
        // The failure run's first run was degraded; the failed run after it writes no event.
        (
            ScheduledRunEvent::Degraded {
                code: "partial".to_owned(),
                text: "partly".to_owned(),
            },
            minute(5),
        ),
        (
            ScheduledRunEvent::Recovered {
                failures: NonZeroU32::new(2).expect("two"),
            },
            minute(4),
        ),
        (
            ScheduledRunEvent::Failed {
                code: "storage".to_owned(),
                text: "first".to_owned(),
            },
            minute(2),
        ),
        (
            ScheduledRunEvent::Worked {
                summary: "removed 3 rows".to_owned(),
            },
            minute(0),
        ),
    ];
    let all = store
        .events(&NAMESPACE, PageLimit::new(100, u64::MAX), None)
        .await
        .expect("events");
    assert_eq!(all.total, 6);
    assert_eq!(all.next_cursor.map(|cursor| cursor.id), None);
    assert_eq!(kinds(&all.items), expected);
    assert!(all.items.iter().all(|event| event.task_name == "cleanup"));

    let first = store
        .events(&NAMESPACE, PageLimit::new(4, u64::MAX), None)
        .await
        .expect("page");
    assert_eq!((first.total, first.limit), (6, 4));
    assert_eq!(kinds(&first.items), expected[..4]);
    let cursor = first.next_cursor.expect("another page");
    let second = store
        .events(
            &NAMESPACE,
            PageLimit::new(4, u64::MAX),
            Some(&IdCursor { id: cursor.id }),
        )
        .await
        .expect("page");
    assert_eq!(second.total, 6);
    assert_eq!(kinds(&second.items), expected[4..]);
    assert!(second.next_cursor.is_none());
    let other = ReverseDns::new("com.astercosm.other");
    assert_eq!(store.statuses(&other).await.expect("statuses"), []);
    assert_eq!(
        store
            .events(&other, PageLimit::new(10, u64::MAX), None)
            .await
            .expect("events")
            .total,
        0
    );
    assert_eq!(
        store
            .events(&other, PageLimit::new(1_001, u64::MAX), None)
            .await
            .expect("events")
            .limit,
        1_000,
        "one over the ceiling is the ceiling"
    );
}

/// The stored severity of a failing task reads back as `Degraded` only when it says so: a missing
/// or unknown value (written outside the store) reads as `Failed`, the worse one.
pub(super) async fn an_odd_severity_reads_as_failed(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("row");
    run(&store, at(0, 0), "runtime-a", degraded("partly")).await;
    for (stored, severity) in [
        ("'degraded'", ScheduledSeverity::Degraded),
        ("NULL", ScheduledSeverity::Failed),
        ("'odd'", ScheduledSeverity::Failed),
    ] {
        db.execute_sql(&format!("UPDATE {TABLE} SET failure_severity = {stored}"))
            .await
            .expect("severity written outside the store");
        assert!(
            matches!(
                status(&store).await.state.health,
                ScheduledHealth::Failing { severity: got, .. } if got == severity
            ),
            "{stored}"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A completion whose claim another runtime took over after it expired writes nothing: not the
/// run status, not an event, not the schedule (invariant 8).
pub(super) async fn a_completion_whose_claim_moved_writes_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("row");
    let stale = store
        .at(at(0, 0))
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due");
    let taken = store
        .at(at(40, 0))
        .claim_scheduled_task(request(&owner("runtime-b")))
        .await
        .expect("claim")
        .expect("the expired claim is taken over");

    assert_eq!(
        store
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim: stale,
                outcome: failed("stale"),
                started_at: at(0, 0),
                finished_at: at(39, 0),
                interval: INTERVAL,
            })
            .await
            .expect("complete"),
        FencedWrite::Fenced
    );
    let unchanged = status(&store).await;
    assert_eq!(unchanged.state.health, ScheduledHealth::Healthy);
    assert_eq!(unchanged.last_run_at, None);
    assert_eq!(unchanged.last_error, None);
    assert_eq!(unchanged.next_run_at, at(0, 0));
    assert_eq!(
        store
            .events(&NAMESPACE, PageLimit::new(10, u64::MAX), None)
            .await
            .expect("events")
            .total,
        0
    );
    assert_eq!(
        column(&db, &KEY.id(), "claim_owner_id").await,
        Some(taken.owner_id.to_string()),
        "the new claim stands"
    );

    db.close().await.expect("close");
    database.cleanup().await;
}

#[cfg(feature = "database-container-tests")]
/// A claim that starts while a completion holds the task's row lock waits for it, and once the
/// completion commits the firing is no longer due: the completion and a takeover never both
/// apply (`PostgreSQL` and `MySQL`; `SQLite` runs one writer at a time).
async fn a_claim_waits_for_a_completion_holding_the_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("row");
    let claim = store
        .at(at(0, 0))
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due");
    let contender_db = second_connection(&database).await;
    let session = Session::of(&contender_db)
        .await
        .expect("session")
        .expect("a server session");
    let contender = super::ensure::preflight_store(&contender_db).await;

    // Past the claim's expiry for both clocks: only the row lock keeps the contender out.
    store.at(at(40, 0));
    let scenario = Scenario::new();
    let locked = scenario.arm("scheduled_task_complete.locked").expect("arm");
    let completer = store.clone();
    let completion = scenario.spawn("completion", async move {
        completer
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim,
                outcome: worked("done"),
                started_at: at(0, 0),
                finished_at: at(39, 0),
                interval: INTERVAL,
            })
            .await
    });
    let paused = locked
        .reached()
        .await
        .expect("the completion holds the row");
    let owner_b = owner("runtime-b");
    let takeover = contender
        .at(at(40, 0))
        .claim_scheduled_task(request(&owner_b));
    tokio::pin!(takeover);
    wait_for_lock_waiter(
        &db,
        &[session],
        &mut takeover,
        "the claim waits for the completion's row lock",
    )
    .await;
    paused.release();
    assert_eq!(
        completion
            .join()
            .await
            .expect("completion task")
            .expect("complete"),
        FencedWrite::Applied
    );
    assert_eq!(takeover.await.expect("claim"), None, "no longer due");
    let done = status(&store).await;
    assert_eq!(done.last_summary.as_deref(), Some("done"));
    assert_eq!(done.next_run_at, at(40, 0) + INTERVAL);

    contender_db.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_a_claim_waits_for_a_completion_holding_the_row() {
    a_claim_waits_for_a_completion_holding_the_row(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_a_claim_waits_for_a_completion_holding_the_row() {
    a_claim_waits_for_a_completion_holding_the_row(Backend::MySql).await;
}
