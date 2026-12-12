//! Two runtimes claim one firing (#449): the claim's `UPDATE` alone decides, whatever the loser
//! read or waited for. `SQLite` runs one writer at a time, so the facade tests cover it.

use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};

use super::*;

/// `MySQL` reads the row before it updates it. Another runtime claims the firing between the two
/// (`scheduled_task_claim.after_read`), and in the second case also completes it, which leaves the
/// row unclaimed and due again at another time. The update must not claim it in either case.
#[tokio::test]
async fn mysql_a_claim_that_read_a_due_row_loses_to_a_later_claim() {
    for completed in [false, true] {
        let (database, db) = Backend::MySql.open().await;
        let store = store_on(&db).await;
        // A clock of its own: the loser's reading is later than everything the winner does.
        let winner = store_on(&db).await;
        winner
            .at(at(0, 0))
            .ensure_scheduled_task(entry())
            .await
            .expect("row");

        let scenario = Scenario::new();
        let after_read = scenario
            .arm("scheduled_task_claim.after_read")
            .expect("arm");
        let claim = scenario.spawn("loser", async move {
            store
                .at(at(20, 0))
                .claim_scheduled_task(request(&owner("runtime-a")))
                .await
        });
        let paused = after_read.reached().await.expect("the row was due");
        // Not a scenario task, so the armed point does not stop it.
        let won = winner
            .at(at(10, 0))
            .claim_scheduled_task(request(&owner("runtime-b")))
            .await
            .expect("claim")
            .expect("due");
        if completed {
            assert_eq!(
                winner
                    .complete_scheduled_task(ScheduledTaskCompletion {
                        claim: won,
                        outcome: ScheduledRunOutcome::Idle,
                        started_at: at(10, 0),
                        finished_at: at(10, 0),
                        interval: Duration::from_secs(5),
                    })
                    .await
                    .expect("complete"),
                FencedWrite::Applied
            );
        }
        paused.release();
        assert_eq!(
            claim.join().await.expect("claim task").expect("claim"),
            None,
            "completed: {completed}"
        );
        let holder = (!completed).then(|| owner("runtime-b").to_string());
        assert_eq!(column(&db, &KEY.id(), "claim_owner_id").await, holder);
        db.close().await.expect("close");
        database.cleanup().await;
    }
}

/// A claim starts while another runtime's claim of the same firing is written but not committed:
/// it waits for that row, and once the other commits it claims nothing.
async fn a_claim_waiting_for_the_row_loses(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("row");
    let winner = second_connection(&database).await;
    let contender_db = second_connection(&database).await;
    let session = Session::of(&contender_db)
        .await
        .expect("session")
        .expect("a server session");
    let contender = ensure::preflight_store(&contender_db).await;

    let txn = aster_forge_db::transaction::begin_write(&winner)
        .await
        .expect("begin");
    let winner_id = owner("runtime-b").to_string();
    txn.execute_sql(&format!(
        "UPDATE {TABLE} SET claim_owner_id = '{winner_id}', \
         claim_expires_at = '2030-01-01 00:00:00'"
    ))
    .await
    .expect("the winner's claim");

    let contender_id = owner("runtime-a");
    let claim = contender
        .at(at(10, 0))
        .claim_scheduled_task(request(&contender_id));
    tokio::pin!(claim);
    wait_for_lock_waiter(
        &db,
        &[session],
        &mut claim,
        "the claim waits for the uncommitted one",
    )
    .await;
    aster_forge_db::transaction::commit(txn)
        .await
        .expect("commit");
    assert_eq!(claim.await.expect("claim"), None);
    assert_eq!(
        column(&db, &KEY.id(), "claim_owner_id").await,
        Some(winner_id)
    );
    contender_db.close().await.expect("close");
    winner.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn postgres_a_claim_waiting_for_the_row_loses() {
    a_claim_waiting_for_the_row_loses(Backend::Postgres).await;
}

#[tokio::test]
async fn mysql_a_claim_waiting_for_the_row_loses() {
    a_claim_waiting_for_the_row_loses(Backend::MySql).await;
}
