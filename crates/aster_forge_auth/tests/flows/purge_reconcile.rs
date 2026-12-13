//! The account purge's reconcile (#706), a step of the account flows' upkeep: every deleted
//! account whose purge has not finished (no `purged_at`) gets a live purge task, a bounded batch
//! per run, so a purge that failed for good or that an operator canceled is queued again, and a
//! deleted account's content always goes.

use aster_forge_auth::accounts::lifecycle::NameAfterDeletion;
use aster_forge_tasks::ScheduledRunOutcome;

use super::deletion::{count, deleted_now};
use super::purge::{content, purged, purges, run_purges};
use super::upkeep::run_upkeep;
use super::*;

/// The reconcile's batch: the deleted accounts one run looks at, at most.
const BATCH: i64 = 64;

/// The ids of the purge tasks, oldest first.
async fn purge_ids(world: &World) -> Vec<i64> {
    world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT id FROM aster_forge_tasks \
             WHERE kind = 'com.astercosm.forge.auth.account_purge' ORDER BY id",
        ))
        .await
        .expect("tasks")
        .into_iter()
        .map(|row| row.try_get_by_index::<i64>(0).expect("id"))
        .collect()
}

/// One upkeep run, which must not fail.
async fn reconcile(world: &World, flows: &AccountFlows<Hooks>) {
    let outcome = run_upkeep(world, flows).await;
    assert!(
        !matches!(outcome, ScheduledRunOutcome::Failed { .. }),
        "{outcome:?}"
    );
}

/// A purge that failed for good (a product error no retry cures) is retried by the next
/// reconcile, and finishes; once its purge is recorded, no reconcile queues it again.
pub(super) async fn a_failed_purge_is_retried_until_it_finishes(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    content(&world, &[(1, 41), (2, 41)]).await;
    world.hooks.0.purge_batch.store(2, Ordering::SeqCst);
    world.hooks.0.fatal_purges.store(1, Ordering::SeqCst);
    seed(&world.db, 41, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let _deleted = deleted_now(&world, &flows, 41, NameAfterDeletion::Reserve).await;
    assert_eq!(run_purges(&world, &flows).await, 1);
    assert_eq!(purges(&world).await, [("failed".to_owned(), None)]);

    reconcile(&world, &flows).await;
    assert_eq!(
        purges(&world).await,
        [("pending".to_owned(), None)],
        "retried"
    );
    assert_eq!(run_purges(&world, &flows).await, 1);
    assert_eq!(
        purges(&world).await,
        [("succeeded".to_owned(), Some(r#"{"batches":1}"#.to_owned()))]
    );
    assert!(purged(&world, 41).await);
    assert_eq!(
        count(&world, "SELECT COUNT(*) FROM product_content").await,
        0
    );

    reconcile(&world, &flows).await;
    assert_eq!(
        purge_ids(&world).await.len(),
        1,
        "a finished purge stays finished"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An operator's cancellation only pauses a purge: the next reconcile queues a new one, which
/// finishes.
pub(super) async fn a_canceled_purge_is_queued_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    content(&world, &[(1, 42)]).await;
    world.hooks.0.purge_batch.store(2, Ordering::SeqCst);
    seed(&world.db, 42, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let _deleted = deleted_now(&world, &flows, 42, NameAfterDeletion::Reserve).await;
    let [task] = purge_ids(&world).await[..] else {
        panic!("one purge");
    };
    let queue = world.tasks.clone();
    let _canceled = with_transaction(&world.db, async |txn| queue.cancel_in(txn, task).await)
        .await
        .expect("cancel");
    assert_eq!(
        run_purges(&world, &flows).await,
        1,
        "the cancellation finishes"
    );
    assert_eq!(purges(&world).await, [("canceled".to_owned(), None)]);

    reconcile(&world, &flows).await;
    assert_eq!(run_purges(&world, &flows).await, 1);
    assert_eq!(
        purges(&world).await,
        [
            ("canceled".to_owned(), None),
            ("succeeded".to_owned(), Some(r#"{"batches":1}"#.to_owned())),
        ]
    );
    assert!(purged(&world, 42).await);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A purge still queued is left as it is: the reconcile adds no second one.
pub(super) async fn a_live_purge_is_not_duplicated(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 43, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let _deleted = deleted_now(&world, &flows, 43, NameAfterDeletion::Reserve).await;
    reconcile(&world, &flows).await;
    reconcile(&world, &flows).await;
    assert_eq!(purges(&world).await, [("pending".to_owned(), None)]);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// One run looks at a batch of deleted accounts (64), in id order: of 65 deleted accounts with no
/// purge task, the first run queues 64, the next the 65th, and the one after (from the first
/// again) none.
pub(super) async fn the_reconcile_is_bounded(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    for id in 100..=100 + BATCH {
        seed(&world.db, id, "proven", "active").await;
    }
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET deleted_at = updated_at, email = NULL, \
             email_standing = NULL, email_proven_at = NULL, status = 'disabled' \
             WHERE id >= 100"
        ))
        .await
        .expect("deleted outside the flows, with no purge queued");
    let (flows, _worker) = world.flows();

    reconcile(&world, &flows).await;
    assert_eq!(purge_ids(&world).await.len(), 64, "one batch");
    reconcile(&world, &flows).await;
    assert_eq!(purge_ids(&world).await.len(), 65, "the rest");
    reconcile(&world, &flows).await;
    assert_eq!(
        purge_ids(&world).await.len(),
        65,
        "every one has a live purge"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
