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
use crate::queue::store::apply::{Applied, TaskChange};
use crate::{LeaseTtl, TaskPhase, TaskRefusal};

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

/// A heartbeat that waits for a cancellation's row lock sees the cancellation once it commits,
/// and is refused: a requested cancellation is never lost to a racing renewal.
async fn a_heartbeat_waiting_for_a_cancellation_is_refused(backend: Backend) {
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
    let refused = heartbeat.await.expect("heartbeat");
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
    other_db.close().await.expect("close");
    tasks.close().await;
}

#[tokio::test]
async fn postgres_races() {
    two_claims_share_one_cluster_quota(Backend::Postgres).await;
    a_heartbeat_waiting_for_a_cancellation_is_refused(Backend::Postgres).await;
}

#[tokio::test]
async fn mysql_races() {
    two_claims_share_one_cluster_quota(Backend::MySql).await;
    a_heartbeat_waiting_for_a_cancellation_is_refused(Backend::MySql).await;
}
