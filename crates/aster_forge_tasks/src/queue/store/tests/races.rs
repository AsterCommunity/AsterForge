//! Concurrent writers, ordered by the lane and row locks (`PostgreSQL` and `MySQL`; `SQLite`
//! runs one writer at a time, so the sequential tests cover it).

#![expect(
    clippy::large_futures,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use sea_orm::{ConnectOptions, Database};

use super::enqueue::claim_one;
use super::executor::lane;
use super::*;
use crate::queue::store::apply::{Applied, TaskChange, TaskFence};
use crate::{LeaseTtl, ProcessingToken, TaskPhase, TaskRefusal};

/// A store over a pool of exactly one connection to the same database, and that connection's
/// server session, for [`wait_for_lock_waiter`].
async fn contender(tasks: &Tasks) -> (DatabaseConnection, TaskStore, ManualClock, Session) {
    let mut options = ConnectOptions::new(tasks.database.url());
    options.max_connections(1).min_connections(1);
    let db = Database::connect(options).await.expect("second connection");
    let (store, clock) = connect(&db).await;
    let session = Session::of(&db)
        .await
        .expect("session")
        .expect("a server session");
    (db, store, clock, session)
}

/// Two instances claim one lane whose cluster quota is one: the second waits for the first's
/// lane lock, then counts the task the first claimed and claims nothing.
async fn two_claims_share_one_cluster_quota(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    tasks.enqueue(at(0), task("render")).await;
    tasks.enqueue(at(0), task("render")).await;
    let (other_db, other, other_clock, session) = contender(&tasks).await;
    other_clock.set(at(10));

    let scenario = Scenario::new();
    let locked = scenario.arm("tasks_claim.lane_locked").expect("arm");
    let first = tasks.at(at(10)).clone();
    let first = scenario.spawn("first", async move {
        first.claim(&lane(&["render"], 5, Some(1))).await
    });
    let paused = locked
        .reached()
        .await
        .expect("the first claim holds the lane");
    let request = lane(&["render"], 5, Some(1));
    let second = other.claim(&request);
    tokio::pin!(second);
    wait_for_lock_waiter(
        &tasks.db,
        &[session],
        &mut second,
        "the second claim waits for the lane",
    )
    .await;
    paused.release();
    let first = first
        .join()
        .await
        .expect("first task")
        .expect("first claim");
    assert_eq!(first.len(), 1, "{first:?}");
    let second = second.await.expect("second claim");
    assert!(second.is_empty(), "the quota is held: {second:?}");
    other_db.close().await.expect("close");
    tasks.close().await;
}

/// A heartbeat that waits for a cancellation's row lock sees the cancellation once it commits:
/// it renews the lease of the handler that has not stopped yet, and the task stays `Canceling`
/// (a requested cancellation is never lost to a racing renewal).
async fn a_heartbeat_waiting_for_a_cancellation_keeps_it(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    let (other_db, other, other_clock, session) = contender(&tasks).await;
    other_clock.set(at(5));

    let scenario = Scenario::new();
    let locked = scenario.arm("tasks_apply.locked").expect("arm");
    let requester = tasks.at(at(4)).clone();
    let id = queued.row.id;
    let cancel = scenario.spawn("cancel", async move {
        requester
            .apply(&NAMESPACE, id, &TaskChange::RequestCancel)
            .await
    });
    let paused = locked
        .reached()
        .await
        .expect("the cancellation holds the row");
    let change = TaskChange::Heartbeat {
        token: claimed.state.token,
        lease_ttl: LeaseTtl::secs::<60>(),
    };
    let namespace = NAMESPACE;
    let heartbeat = other.apply(&namespace, id, &change);
    tokio::pin!(heartbeat);
    wait_for_lock_waiter(
        &tasks.db,
        &[session],
        &mut heartbeat,
        "the heartbeat waits for the row",
    )
    .await;
    paused.release();
    let canceled = cancel.join().await.expect("cancel task").expect("cancel");
    assert!(
        matches!(&canceled, Applied::Written { task, .. } if matches!(task.state.phase, TaskPhase::Canceling { .. })),
        "{canceled:?}"
    );
    // The heartbeat renews the lease of the handler that has not stopped yet, and the
    // cancellation stands.
    let renewed = heartbeat.await.expect("heartbeat");
    assert!(
        matches!(&renewed, Applied::Written { task, .. } if matches!(task.state.phase, TaskPhase::Canceling { .. })),
        "{renewed:?}"
    );
    other_db.close().await.expect("close");
    tasks.close().await;
}

/// A product transaction that fenced the worker's task holds its row: a claim after the lease
/// ended passes over it instead of reclaiming it, and a cancellation waits for the fence's
/// transaction. Once it commits, both go through.
async fn a_fence_holds_off_reclaims_and_cancellations(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    let (other_db, other, other_clock, session) = contender(&tasks).await;

    let txn = aster_forge_db::transaction::begin_write(&tasks.db)
        .await
        .expect("the product's transaction");
    let fence = tasks
        .at(at(2))
        .fence_in(&txn, &NAMESPACE, queued.row.id, claimed.state.token)
        .await
        .expect("fence");
    assert_eq!(fence, TaskFence::Held);

    // The lease ended at 61: a claim at 100 would reclaim the task, but the fence holds it.
    other_clock.set(at(100));
    let reclaimed = other
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(
        reclaimed.is_empty(),
        "no reclaim while the fence holds the row: {reclaimed:?}"
    );

    let namespace = NAMESPACE;
    let cancel = other.apply(&namespace, queued.row.id, &TaskChange::RequestCancel);
    tokio::pin!(cancel);
    wait_for_lock_waiter(
        &tasks.db,
        &[session],
        &mut cancel,
        "the cancellation waits for the fence's transaction",
    )
    .await;
    aster_forge_db::transaction::commit(txn)
        .await
        .expect("commit");
    let canceled = cancel.await.expect("cancel");
    assert!(
        matches!(&canceled, Applied::Written { task, .. } if matches!(task.state.phase, TaskPhase::Canceling { .. })),
        "{canceled:?}"
    );
    // Now `Canceling` with an ended lease: the cancellation consumer's to finish, not a lane's.
    let lane_claim = other
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim");
    assert!(lane_claim.is_empty(), "{lane_claim:?}");
    let after = other
        .claim_cancellations(&namespace, &["render"], 1, LeaseTtl::secs::<60>())
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(after.len(), 1, "reclaimed once the fence ended: {after:?}");
    other_db.close().await.expect("close");
    tasks.close().await;
}

/// A worker's release that waits for a cancellation's row lock sees the cancellation once it
/// commits and is refused: a release never erases a requested cancellation.
async fn a_release_waiting_for_a_cancellation_is_refused(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    let (other_db, other, other_clock, session) = contender(&tasks).await;
    other_clock.set(at(5));

    let scenario = Scenario::new();
    let locked = scenario.arm("tasks_apply.locked").expect("arm");
    let requester = tasks.at(at(4)).clone();
    let id = queued.row.id;
    let cancel = scenario.spawn("cancel", async move {
        requester
            .apply(&NAMESPACE, id, &TaskChange::RequestCancel)
            .await
    });
    let paused = locked
        .reached()
        .await
        .expect("the cancellation holds the row");
    let change = TaskChange::Release {
        token: claimed.state.token,
    };
    let namespace = NAMESPACE;
    let release = other.apply(&namespace, id, &change);
    tokio::pin!(release);
    wait_for_lock_waiter(
        &tasks.db,
        &[session],
        &mut release,
        "the release waits for the row",
    )
    .await;
    paused.release();
    cancel.join().await.expect("cancel task").expect("cancel");
    let refused = release.await.expect("release");
    assert!(
        matches!(
            refused,
            Applied::Refused {
                refusal: TaskRefusal::CancellationRequested,
                ..
            }
        ),
        "{refused:?}"
    );
    assert_eq!(
        tasks.row(id).await.status,
        "canceling",
        "the cancellation stands"
    );
    other_db.close().await.expect("close");
    tasks.close().await;
}

/// A claim passes over a due task another transaction holds (`SKIP LOCKED`) without waiting for
/// it and without spending the slot: it claims the next due task.
async fn a_claim_passes_over_a_task_another_transaction_holds(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let held = tasks.enqueue(at(0), task("render")).await;
    let next = tasks.enqueue(at(1), task("render")).await;
    let txn = aster_forge_db::transaction::begin_write(&tasks.db)
        .await
        .expect("another transaction");
    // The fence locks the row whatever it finds; a queued task is not held by a worker.
    let fence = tasks
        .at(at(2))
        .fence_in(&txn, &NAMESPACE, held.row.id, ProcessingToken::new(0))
        .await
        .expect("fence");
    assert_eq!(fence, TaskFence::Refused(TaskRefusal::Stale));
    let (other_db, other, other_clock, _session) = contender(&tasks).await;
    other_clock.set(at(5));
    let claimed = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        other.claim(&lane(&["render"], 1, Some(1))),
    )
    .await
    .expect("the claim does not wait for the held task")
    .expect("claim")
    .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [next.row.id]
    );
    aster_forge_db::transaction::rollback(txn)
        .await
        .expect("rollback");
    other_db.close().await.expect("close");
    tasks.close().await;
}

/// Two instances' first claims on a lane without a row (`MySQL`): the first reads the missing
/// row (a gap lock under `REPEATABLE READ`) and pauses; the second's ensure of the lane row waits
/// for it. Neither inserts the row inside the claim's own transaction, so the first's commit lets
/// the second through, and both claims succeed instead of one failing as a deadlock (1213).
async fn two_first_claims_of_a_lane_do_not_deadlock(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    tasks.enqueue(at(0), task("render")).await;
    tasks.enqueue(at(0), task("render")).await;
    let (other_db, other, other_clock, session) = contender(&tasks).await;
    other_clock.set(at(5));

    let scenario = Scenario::new();
    let absent = scenario.arm("tasks_claim.lane_absent").expect("arm");
    let first = tasks.at(at(5)).clone();
    let first = scenario.spawn("first", async move {
        first.claim(&lane(&["render"], 1, None)).await
    });
    let paused = absent
        .reached()
        .await
        .expect("the first claim read no lane row");
    let request = lane(&["render"], 1, None);
    let second = other.claim(&request);
    tokio::pin!(second);
    wait_for_lock_waiter(
        &tasks.db,
        &[session],
        &mut second,
        "the second claim's lane ensure waits for the first's gap lock",
    )
    .await;
    paused.release();
    // Both run on: each one's ensure may wait for the other's.
    let (first, second) = tokio::join!(first.join(), second);
    let first = first.expect("first task").expect("first claim");
    let second = second.expect("second claim: no deadlock");
    assert_eq!(first.len() + second.len(), 2, "{first:?} {second:?}");
    other_db.close().await.expect("close");
    tasks.close().await;
}

#[tokio::test]
async fn postgres_races() {
    two_claims_share_one_cluster_quota(Backend::Postgres).await;
    a_heartbeat_waiting_for_a_cancellation_keeps_it(Backend::Postgres).await;
    a_fence_holds_off_reclaims_and_cancellations(Backend::Postgres).await;
    a_release_waiting_for_a_cancellation_is_refused(Backend::Postgres).await;
    a_claim_passes_over_a_task_another_transaction_holds(Backend::Postgres).await;
}

#[tokio::test]
async fn mysql_races() {
    two_first_claims_of_a_lane_do_not_deadlock(Backend::MySql).await;
    two_claims_share_one_cluster_quota(Backend::MySql).await;
    a_heartbeat_waiting_for_a_cancellation_keeps_it(Backend::MySql).await;
    a_fence_holds_off_reclaims_and_cancellations(Backend::MySql).await;
    a_release_waiting_for_a_cancellation_is_refused(Backend::MySql).await;
    a_claim_passes_over_a_task_another_transaction_holds(Backend::MySql).await;
}
