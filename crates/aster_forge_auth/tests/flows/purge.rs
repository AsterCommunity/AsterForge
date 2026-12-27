//! The account purge a deletion queues (#706): Forge's `AccountPurge` task runs the product's
//! `purge_deleted_in` batch by batch, each in a transaction of its own under the deleted
//! account's lock, applying each batch's effects by its outcome.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::time::Duration;

use aster_forge_auth::accounts::lifecycle::NameAfterDeletion;
use aster_forge_auth::flows::{AccountPurge, AccountPurgePayload};
use aster_forge_tasks::{
    LaneLimits, LeaseTtl, NewTask, PollIntervals, TaskConsumerConfig, TaskLaneName,
    TaskLaneSettings, TaskRunConfig,
};

use super::admin::find_account;
use super::deletion::{count, deleted_now};
use super::*;

/// One task at a time, on every lane.
struct Lanes;

impl TaskLaneSettings for Lanes {
    fn limits(&self, _: TaskLaneName) -> LaneLimits {
        LaneLimits {
            local: 1,
            cluster: None,
        }
    }

    fn poll(&self) -> PollIntervals {
        PollIntervals {
            interval: Duration::from_secs(1),
            idle_max: Duration::from_secs(1),
        }
    }
}

/// Runs every due purge now, as the product's consumers would, and returns how many attempts ran.
pub(super) async fn run_purges(world: &World, flows: &AccountFlows<Hooks>) -> usize {
    let stats = world
        .tasks
        .consumers(
            TaskRunConfig {
                lease_ttl: LeaseTtl::secs::<60>(),
                heartbeat: Duration::from_secs(10),
                temp_root: std::env::temp_dir().join("aster-forge-auth-purge"),
                shutdown: TaskConsumerConfig::default(),
            },
            Lanes,
        )
        .lane(TaskLaneName::MAINTENANCE)
        .handler(flows.account_purge())
        .run_due()
        .await
        .expect("run due");
    stats.claimed
}

/// The purge tasks' status and result, by id.
pub(super) async fn purges(world: &World) -> Vec<(String, Option<String>)> {
    world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT status, result_json FROM aster_forge_tasks \
             WHERE kind = 'com.astercosm.forge.auth.account_purge' ORDER BY id",
        ))
        .await
        .expect("tasks")
        .into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<String>(0).expect("status"),
                row.try_get_by_index::<Option<String>>(1).expect("result"),
            )
        })
        .collect()
}

/// The product's content table, with `rows` (id, account) in it.
pub(super) async fn content(world: &World, rows: &[(i64, i64)]) {
    world
        .db
        .execute_sql(
            "CREATE TABLE product_content (id BIGINT NOT NULL PRIMARY KEY, account_id BIGINT NOT NULL)",
        )
        .await
        .expect("content table");
    for (id, account) in rows {
        world
            .db
            .execute_sql(&format!(
                "INSERT INTO product_content (id, account_id) VALUES ({id}, {account})"
            ))
            .await
            .expect("content row");
    }
}

/// Whether the account `id`'s purge is recorded as finished (`purged_at`).
pub(super) async fn purged(world: &World, id: i64) -> bool {
    count(
        world,
        &format!("SELECT COUNT(*) FROM {ACCOUNTS_TABLE} WHERE id = {id} AND purged_at IS NOT NULL"),
    )
    .await
        == 1
}

/// The ids each purge batch deleted, with whether it committed.
fn batches(world: &World) -> Vec<(Vec<i64>, bool)> {
    world.hooks.0.purged.lock().expect("purged").clone()
}

/// A deletion queues the purge; the purge runs the product's batches (two rows each) in their own
/// transactions until it answers `Done`, each batch's effects seeing its commit, and touches no
/// other account's content.
pub(super) async fn the_purge_runs_the_products_batches_until_done(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    content(
        &world,
        &[(1, 31), (2, 31), (3, 31), (4, 31), (5, 31), (6, 32)],
    )
    .await;
    world.hooks.0.purge_batch.store(2, Ordering::SeqCst);
    seed(&world.db, 31, "proven", "active").await;
    seed(&world.db, 32, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let _deleted = deleted_now(&world, &flows, 31, NameAfterDeletion::Reserve).await;
    assert_eq!(purges(&world).await, [("pending".to_owned(), None)]);

    assert_eq!(run_purges(&world, &flows).await, 1);
    assert_eq!(
        purges(&world).await,
        [("succeeded".to_owned(), Some(r#"{"batches":3}"#.to_owned()))]
    );
    assert_eq!(
        batches(&world),
        [(vec![1, 2], true), (vec![3, 4], true), (vec![5], true)]
    );
    assert_eq!(
        count(
            &world,
            "SELECT COUNT(*) FROM product_content WHERE account_id = 31"
        )
        .await,
        0,
        "the account's content is gone"
    );
    assert_eq!(
        count(
            &world,
            "SELECT COUNT(*) FROM product_content WHERE account_id = 32"
        )
        .await,
        1,
        "another account's stays"
    );
    assert!(purged(&world, 31).await, "recorded with the last batch");
    assert!(!purged(&world, 32).await, "a live account has no record");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A purge of a live account (never deleted) or of an unknown id runs no batch: the product's
/// hook is not asked, and the task succeeds with none.
pub(super) async fn a_purge_of_a_live_or_unknown_account_runs_no_batch(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 33, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let queue = world.tasks.clone();
    with_transaction(&world.db, async |txn| {
        for account_id in [33, 99] {
            let _queued = queue
                .enqueue_in(
                    txn,
                    NewTask::<AccountPurge<Hooks>>::new(
                        "Account purge",
                        AccountPurgePayload { account_id },
                    ),
                )
                .await
                .expect("enqueue");
        }
        Ok::<_, aster_forge_db::DbError>(())
    })
    .await
    .expect("enqueue");

    assert_eq!(run_purges(&world, &flows).await, 2);
    let done = ("succeeded".to_owned(), Some(r#"{"batches":0}"#.to_owned()));
    assert_eq!(purges(&world).await, [done.clone(), done]);
    assert!(
        world.hooks.0.purge_calls.lock().expect("calls").is_empty(),
        "no batch ran"
    );
    assert_eq!(
        find_account(&world, 33).await.status(),
        AccountStatus::Active,
        "the live account is untouched"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A batch that fails retryably rolls back (its rows come back, its effects see no commit) and
/// the task waits for its retry, which purges from what is left.
pub(super) async fn a_failing_batch_rolls_back_and_is_retried(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    content(&world, &[(1, 34), (2, 34), (3, 34)]).await;
    world.hooks.0.purge_batch.store(2, Ordering::SeqCst);
    world.hooks.0.failing_purges.store(1, Ordering::SeqCst);
    seed(&world.db, 34, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let _deleted = deleted_now(&world, &flows, 34, NameAfterDeletion::Reserve).await;

    assert_eq!(run_purges(&world, &flows).await, 1);
    assert_eq!(purges(&world).await, [("retry".to_owned(), None)]);
    assert_eq!(batches(&world), [(vec![1, 2], false)]);
    assert_eq!(
        count(&world, "SELECT COUNT(*) FROM product_content").await,
        3,
        "the failed batch rolled back"
    );
    assert!(!purged(&world, 34).await, "nothing recorded");

    world.clock.set(at(T0 + 3600));
    assert_eq!(run_purges(&world, &flows).await, 1);
    assert_eq!(
        purges(&world).await,
        [("succeeded".to_owned(), Some(r#"{"batches":2}"#.to_owned()))]
    );
    assert_eq!(
        batches(&world),
        [(vec![1, 2], false), (vec![1, 2], true), (vec![3], true)]
    );
    assert_eq!(
        count(&world, "SELECT COUNT(*) FROM product_content").await,
        0
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A product error that no retry cures ends the purge `failed` at once, rolled back, with the
/// product's error in its text; nothing is recorded as purged.
pub(super) async fn a_fatal_batch_ends_the_purge_failed(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    content(&world, &[(1, 35), (2, 35)]).await;
    world.hooks.0.purge_batch.store(2, Ordering::SeqCst);
    world.hooks.0.fatal_purges.store(1, Ordering::SeqCst);
    seed(&world.db, 35, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let _deleted = deleted_now(&world, &flows, 35, NameAfterDeletion::Reserve).await;

    assert_eq!(run_purges(&world, &flows).await, 1);
    assert_eq!(purges(&world).await, [("failed".to_owned(), None)]);
    assert_eq!(
        last_error(&world).await,
        "the product's purge failed: the test hook failed"
    );
    assert_eq!(batches(&world), [(vec![1, 2], false)]);
    assert!(!purged(&world, 35).await);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A retryable product error is tried again, five attempts in all (the clock passing each
/// retry's delay), and the fifth failure is final.
pub(super) async fn five_retryable_failures_end_the_purge_failed(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    content(&world, &[(1, 36)]).await;
    world.hooks.0.purge_batch.store(2, Ordering::SeqCst);
    world.hooks.0.failing_purges.store(5, Ordering::SeqCst);
    seed(&world.db, 36, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let _deleted = deleted_now(&world, &flows, 36, NameAfterDeletion::Reserve).await;

    for attempt in 1..=5 {
        world.clock.set(at(T0 + 3600 * attempt));
        assert_eq!(run_purges(&world, &flows).await, 1, "attempt {attempt}");
        let status = if attempt < 5 { "retry" } else { "failed" };
        assert_eq!(
            purges(&world).await,
            [(status.to_owned(), None)],
            "attempt {attempt}"
        );
    }
    assert!(!purged(&world, 36).await);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The purge task's last error text.
async fn last_error(world: &World) -> String {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT last_error FROM aster_forge_tasks \
             WHERE kind = 'com.astercosm.forge.auth.account_purge'",
        ))
        .await
        .expect("task")
        .expect("a row")
        .try_get_by_index::<String>(0)
        .expect("text")
}
