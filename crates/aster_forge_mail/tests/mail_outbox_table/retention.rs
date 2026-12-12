//! Retention of finished rows (#749): `delete_expired` deletes sent, failed and superseded rows
//! that finished before the cutoff, in bounded batches, never an unfinished row.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroU32;

use aster_forge_mail::MailOutboxRetention as _;

/// The retention these tests pass: 90 days, a product's usual setting.
const DEFAULT_MAIL_OUTBOX_RETENTION: std::time::Duration = std::time::Duration::from_hours(90 * 24);

use super::failures::RefusingSender;
use super::*;

fn limit(rows: u32) -> NonZeroU32 {
    NonZeroU32::new(rows).expect("non-zero")
}

/// Sets row `id`'s status with SQL, keeping its times: a fixture in any dispatch state, finished
/// when the store's clock queued it.
async fn set_status(db: &DatabaseConnection, id: i64, status: &str) {
    db.execute_raw(Statement::from_string(
        db.get_database_backend(),
        format!("UPDATE {TABLE} SET status = '{status}' WHERE id = {id}"),
    ))
    .await
    .expect("set the status");
}

/// The ids left in the table, ascending.
async fn remaining_ids(db: &DatabaseConnection) -> Vec<i64> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT id FROM {TABLE} ORDER BY id"),
    ))
    .await
    .expect("read the ids")
    .into_iter()
    .map(|row| row.try_get_by_index(0).expect("id"))
    .collect()
}

/// Queues `count` rows at `at` and marks them sent with SQL; returns their ids, ascending.
async fn sent_rows(
    store: &MailOutboxStore,
    clock: &ManualClock,
    db: &DatabaseConnection,
    at: DateTime<Utc>,
    count: usize,
) -> Vec<i64> {
    let mut ids = Vec::with_capacity(count);
    for _ in 0..count {
        let id = enqueue(at_time(store, clock, at), db, request("old@example.com"))
            .await
            .expect("row")
            .created()
            .id;
        set_status(db, id, "sent").await;
        ids.push(id);
    }
    ids
}

/// Only finished rows (sent, failed, superseded) that finished strictly before the store's
/// reading minus the retention are deleted: a pending, processing or retry row stays however
/// old, and a finished row exactly at the cutoff stays. A mail sent through the dispatcher is
/// deleted once `DEFAULT_MAIL_OUTBOX_RETENTION` has passed since it was sent. A retention
/// reaching back before the Unix epoch deletes nothing, and a reading no backend stores is
/// `Clock`.
pub(super) async fn retention_deletes_only_finished_rows_past_the_cutoff(backend: Backend) {
    use chrono::TimeZone as _;

    let (database, db) = backend.open().await;
    let start = instant();
    let (store, clock) = dispatcher(&db, start).await;
    // A mail sent through the dispatcher: `updated_at` is its send time, `start`.
    let delivered = enqueue(
        at_time(&store, &clock, start),
        &db,
        request("sent@example.com"),
    )
    .await
    .expect("row")
    .created()
    .id;
    assert_eq!(claimed_at(&store, &clock, start).await, 1, "sent");
    let mut finished = vec![delivered];
    let mut unfinished = Vec::new();
    for (status, done) in [
        ("pending", false),
        ("processing", false),
        ("retry", false),
        ("sent", true),
        ("failed", true),
        ("superseded", true),
    ] {
        let id = enqueue(
            at_time(&store, &clock, start),
            &db,
            request("old@example.com"),
        )
        .await
        .expect("row")
        .created()
        .id;
        set_status(&db, id, status).await;
        if done {
            finished.push(id);
        } else {
            unfinished.push(id);
        }
    }
    let edge = sent_rows(&store, &clock, &db, start + TICK, 1).await;
    let retention = DEFAULT_MAIL_OUTBOX_RETENTION;
    let past = start + Duration::from_std(retention).expect("retention") + TICK;

    let before_epoch = Utc.with_ymd_and_hms(1969, 12, 31, 23, 59, 59).unwrap();
    assert!(matches!(
        at_time(&store, &clock, before_epoch)
            .delete_expired(std::time::Duration::ZERO, NonZeroU32::MAX)
            .await,
        Err(MailOutboxStoreError::Clock(_))
    ));
    // A finite retention reaching back before the Unix epoch (and before the year 1000, which
    // `MySQL` refuses to bind), and one past `chrono`'s range.
    for before_epoch in [
        std::time::Duration::from_hours(3000 * 365 * 24),
        std::time::Duration::MAX,
    ] {
        assert_eq!(
            at_time(&store, &clock, past)
                .delete_expired(before_epoch, NonZeroU32::MAX)
                .await
                .expect("delete nothing"),
            0,
            "a retention reaching back before the Unix epoch"
        );
    }
    assert_eq!(
        at_time(&store, &clock, past - TICK)
            .delete_expired(retention, NonZeroU32::MAX)
            .await
            .expect("delete nothing"),
        0,
        "a row finished exactly at the cutoff stays"
    );
    assert_eq!(
        at_time(&store, &clock, past)
            .delete_expired(retention, NonZeroU32::MAX)
            .await
            .expect("delete"),
        4,
        "the sent, failed and superseded rows before the cutoff"
    );
    let mut left = unfinished;
    left.extend(edge);
    assert_eq!(remaining_ids(&db).await, left);
    assert!(finished.iter().all(|id| !left.contains(id)));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Retention deletes at most `limit` rows per call, lowest id first, in batches of 256 keys: a
/// call over more than one batch deletes them all, a call that deletes fewer than `limit` has
/// left no expired row, and a row inside the retention stays.
pub(super) async fn retention_deletes_in_bounded_batches(backend: Backend) {
    let (database, db) = backend.open().await;
    let start = instant();
    let (store, clock) = dispatcher(&db, start).await;
    let expired = sent_rows(&store, &clock, &db, start, 300).await;
    let fresh = sent_rows(&store, &clock, &db, start + Duration::days(2), 1).await;
    let later = at_time(&store, &clock, start + Duration::days(2));
    let retention = std::time::Duration::from_hours(24);

    assert_eq!(
        later
            .delete_expired(retention, limit(10))
            .await
            .expect("ten"),
        10
    );
    let left = remaining_ids(&db).await;
    assert_eq!(
        left.first(),
        expired.get(10),
        "the ten lowest ids went first"
    );
    // Past one batch: 256 then 34, in one call.
    assert_eq!(
        later
            .delete_expired(retention, limit(1000))
            .await
            .expect("the rest"),
        290
    );
    assert_eq!(
        later
            .delete_expired(retention, limit(1000))
            .await
            .expect("none left"),
        0
    );
    assert_eq!(
        remaining_ids(&db).await,
        fresh,
        "the row inside the retention stays"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A row another transaction holds is skipped, not waited for: the call deletes every other
/// expired row, past the first batch included (a full batch that skipped a row is not the end),
/// and the held row stays for a later tick. `PostgreSQL` and `MySQL` only: on `SQLite` a held
/// write lock blocks every writer.
#[cfg(feature = "database-container-tests")]
pub(super) async fn retention_skips_a_held_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let start = instant();
    let (store, clock) = dispatcher(&db, start).await;
    let expired = sent_rows(&store, &clock, &db, start, 300).await;
    let held = *expired.first().expect("a row");
    let holder = second_connection(&database).await;
    let later = at_time(&store, &clock, start + Duration::days(2));
    let retention = std::time::Duration::from_hours(24);
    let deleted = transaction::with_transaction(&holder, async |txn| {
        txn.query_one_raw(Statement::from_string(
            txn.get_database_backend(),
            format!("SELECT id FROM {TABLE} WHERE id = {held} FOR UPDATE"),
        ))
        .await?;
        let deleted = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            later.delete_expired(retention, NonZeroU32::MAX),
        )
        .await
        .expect("the cleanup does not wait for the held row")
        .expect("delete");
        Ok::<_, aster_forge_db::DbError>(deleted)
    })
    .await
    .expect("the holder commits");
    assert_eq!(deleted, 299, "every expired row but the held one");
    assert_eq!(remaining_ids(&db).await, [held], "the held row stays");
    holder.close().await.expect("close the holder");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The oldest rows are held, a whole batch of them (256) ahead of 44 free ones: the first batch
/// selects only held rows and deletes nothing, so the call ends at once, deleting nothing,
/// instead of selecting the same held head again and again. The free rows wait for a later run,
/// once the head is no longer held. `PostgreSQL` and `MySQL` only, as above.
#[cfg(feature = "database-container-tests")]
pub(super) async fn retention_stops_at_a_batch_of_held_rows(backend: Backend) {
    let (database, db) = backend.open().await;
    let start = instant();
    let (store, clock) = dispatcher(&db, start).await;
    let expired = sent_rows(&store, &clock, &db, start, 300).await;
    let last_held = *expired.get(255).expect("a whole batch");
    let holder = second_connection(&database).await;
    let later = at_time(&store, &clock, start + Duration::days(2));
    let retention = std::time::Duration::from_hours(24);
    let deleted = transaction::with_transaction(&holder, async |txn| {
        txn.query_all_raw(Statement::from_string(
            txn.get_database_backend(),
            format!("SELECT id FROM {TABLE} WHERE id <= {last_held} ORDER BY id FOR UPDATE"),
        ))
        .await?;
        let deleted = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            later.delete_expired(retention, NonZeroU32::MAX),
        )
        .await
        .expect("the cleanup stops instead of spinning on the held head")
        .expect("delete");
        Ok::<_, aster_forge_db::DbError>(deleted)
    })
    .await
    .expect("the holder commits");
    assert_eq!(deleted, 0, "the first batch is all held: the call ends");
    assert_eq!(remaining_ids(&db).await, expired, "every row stays");
    assert_eq!(
        later
            .delete_expired(retention, NonZeroU32::MAX)
            .await
            .expect("delete"),
        300,
        "released, the next run deletes them all"
    );
    holder.close().await.expect("close the holder");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The age is counted from when a row finished (`updated_at`, written by its final mark), not
/// from when it was queued: a mail queued at `start` and sent, or failed for good, through the
/// dispatcher a whole retention later stays one tick after `start + retention`, and goes once a
/// retention has passed since it finished.
pub(super) async fn retention_counts_from_when_a_row_finished(backend: Backend) {
    let (database, db) = backend.open().await;
    let start = instant();
    let (store, clock) = dispatcher(&db, start).await;
    let retention = std::time::Duration::from_hours(24);
    let finished_at = start + Duration::from_std(retention).expect("retention");
    let sent = enqueue(
        at_time(&store, &clock, start),
        &db,
        request("sent@example.com"),
    )
    .await
    .expect("row")
    .created()
    .id;
    assert_eq!(claimed_at(&store, &clock, finished_at).await, 1, "sent");
    let failed = enqueue(
        at_time(&store, &clock, start),
        &db,
        request("refused@example.com"),
    )
    .await
    .expect("row")
    .created()
    .id;
    let refusing: Arc<dyn MailSender> = Arc::new(RefusingSender(550));
    assert_eq!(
        claimed_through(&store, &clock, &refusing, finished_at).await,
        1,
        "failed for good"
    );
    for (id, status) in [
        (sent, MailOutboxStatus::Sent),
        (failed, MailOutboxStatus::Failed),
    ] {
        let row = store.find(id).await.expect("find").expect("row");
        assert_eq!(
            (row.status, row.created_at, row.updated_at),
            (status, start, finished_at)
        );
    }
    assert_eq!(
        at_time(&store, &clock, finished_at + TICK)
            .delete_expired(retention, NonZeroU32::MAX)
            .await
            .expect("delete nothing"),
        0,
        "queued a retention ago, finished just now"
    );
    assert_eq!(remaining_ids(&db).await, [sent, failed]);
    assert_eq!(
        at_time(
            &store,
            &clock,
            finished_at + Duration::from_std(retention).expect("retention") + TICK
        )
        .delete_expired(retention, NonZeroU32::MAX)
        .await
        .expect("delete"),
        2,
        "a retention after they finished"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
