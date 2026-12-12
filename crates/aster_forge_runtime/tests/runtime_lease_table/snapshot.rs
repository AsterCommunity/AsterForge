//! The test-support read `find` (feature `test-support`): the lease row as stored, through an
//! acquisition, a renewal, an expiry, a takeover and a release.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// `find` equals a raw read of the row after every step, keeps returning it after it expired
/// and after a release (where `current_holder` returns `None`), keeps the row's `created_at`
/// across a takeover, and returns `None` for a lease never acquired.
pub(super) async fn find_reads_the_row_as_stored(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let released_marker = async || {
        store
            .store
            .find(&LEASE_ID)
            .await
            .expect("find")
            .map(|row| row.is_released())
    };
    let find = async || {
        store
            .store
            .find(&LEASE_ID)
            .await
            .expect("find")
            .map(|row| StoredLease {
                owner_id: row.owner.owner_id,
                generation: row.owner.generation,
                expires_at: row.owner.expires_at,
                last_renewed_at: row.last_renewed_at,
                created_at: row.created_at,
                updated_at: row.updated_at,
            })
    };
    assert_eq!(find().await, None, "never acquired");

    let given = utc("2026-06-01T12:00:00.123456Z");
    assert_eq!(
        acquire(&store, "node-a", given, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let acquired = stored_lease(&db).await;
    assert_eq!(find().await.as_ref(), Some(&acquired));
    assert_eq!(acquired.created_at, given);
    assert_eq!(released_marker().await, Some(false));

    let renewed_at = given + chrono::Duration::seconds(10);
    assert_eq!(
        store
            .renew(
                &fence("node-a", 1),
                renewed_at,
                renewed_at + chrono::Duration::seconds(30)
            )
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    let renewed = find().await.expect("row");
    assert_eq!(renewed, stored_lease(&db).await);
    assert_eq!(renewed.last_renewed_at, renewed_at);

    // Expired: current_holder hides it, find does not.
    let expired_at = renewed.expires_at;
    assert_eq!(holder_at(&db, &LEASE_ID, expired_at).await, None);
    assert_eq!(find().await.as_ref(), Some(&renewed));
    assert_eq!(
        released_marker().await,
        Some(false),
        "expired is not released"
    );

    // A takeover updates the row in place: created_at stays, the owner and generation move.
    assert_eq!(
        acquire(&store, "node-b", expired_at, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    let taken_over = find().await.expect("row");
    assert_eq!(taken_over, stored_lease(&db).await);
    assert_eq!(taken_over.created_at, acquired.created_at);
    assert_eq!(taken_over.owner_id, owner("node-b").to_string());
    assert_eq!(taken_over.generation, 2);

    // Released: the row stays, expiring at the epoch.
    store
        .release(&fence("node-b", 2), expired_at)
        .await
        .expect("release");
    let released = find().await.expect("the released row");
    assert_eq!(released, stored_lease(&db).await);
    assert_eq!(released.expires_at, DateTime::UNIX_EPOCH);
    assert_eq!(released_marker().await, Some(true), "the release marker");
    assert_eq!(holder_at(&db, &LEASE_ID, expired_at).await, None);

    assert_eq!(
        store.store.find(&OTHER_LEASE_ID).await.expect("find"),
        None,
        "another lease id has no row"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
