//! Stored values and statements: timestamps as a fresh read sees them, and what each acquisition
//! runs (#211, #449).

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// Every timestamp the store writes is truncated to microseconds the same way on every backend,
/// including just before 2000 (where `PostgreSQL`'s wire format counts from; its driver used to
/// round sub-microsecond times there up): a fresh
/// read on a connection the writes never used equals what each operation was given, truncated,
/// after the first acquisition, a renewal, a release and a takeover, each a microsecond apart so
/// that every written field moves and every kept one is seen to stay. A contender's standby
/// reports the stored expiry. The contender has a pool of its own; `reader` only reads.
pub(super) async fn stored_timestamps_equal_a_fresh_read(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let reader = second_connection(&database).await;
    let contender_db = second_connection(&database).await;
    let contender = store_on(&contender_db).await;
    let cases = [
        (
            utc("2026-06-01T12:00:00.123456789Z"),
            utc("2026-06-01T12:00:00.123456Z"),
        ),
        (
            utc("1999-12-31T23:59:59.999999999Z"),
            utc("1999-12-31T23:59:59.999999Z"),
        ),
    ];
    for (given, stored) in cases {
        db.execute_sql("DELETE FROM aster_forge_runtime_leases")
            .await
            .expect("clear leases");
        let ttl = chrono::Duration::seconds(30);

        // The first acquisition.
        assert_eq!(
            acquire(&store, "node-a", given, 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 1 },
            "{given}"
        );
        assert_eq!(
            stored_lease(&reader).await,
            StoredLease {
                owner_id: owner("node-a").to_string(),
                generation: 1,
                expires_at: stored + ttl,
                last_renewed_at: stored,
                created_at: stored,
                updated_at: stored,
            },
            "acquired at {given}"
        );
        // A contender sees the holder's stored expiry, through the store.
        assert_eq!(
            acquire(&contender, "node-b", given, 30).await,
            RuntimeLeaseAcquire::Standby {
                owner: Some(RuntimeLeaseOwner {
                    owner_id: owner("node-a").to_string(),
                    generation: 1,
                    expires_at: stored + ttl,
                }),
            },
            "standby at {given}"
        );

        assert_later_steps(&store, &contender, &reader, given, stored).await;
    }
    contender_db.close().await.expect("close");
    reader.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Renew, release and takeover of the lease acquired at `given` (stored as `stored`), each a
/// microsecond after the previous step.
async fn assert_later_steps(
    store: &Leases,
    contender: &Leases,
    reader: &DatabaseConnection,
    given: DateTime<Utc>,
    stored: DateTime<Utc>,
) {
    let ttl = chrono::Duration::seconds(30);
    // Each later step one microsecond on (and still sub-microsecond): every field it
    // writes moves, every field it keeps stays.
    let step = |micros: i64| given + chrono::Duration::microseconds(micros);
    let stored_step = |micros: i64| stored + chrono::Duration::microseconds(micros);

    // A renewal moves expiry, last renewal and update, never creation or generation.
    assert_eq!(
        store
            .renew(&fence("node-a", 1), step(1), step(1) + ttl)
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    assert_eq!(
        stored_lease(reader).await,
        StoredLease {
            owner_id: owner("node-a").to_string(),
            generation: 1,
            expires_at: stored_step(1) + ttl,
            last_renewed_at: stored_step(1),
            created_at: stored,
            updated_at: stored_step(1),
        },
        "renewed at {given}"
    );

    // A release expires the row at the epoch and moves only the update.
    store
        .release(&fence("node-a", 1), step(2))
        .await
        .expect("release");
    assert_eq!(
        stored_lease(reader).await,
        StoredLease {
            owner_id: owner("node-a").to_string(),
            generation: 1,
            expires_at: DateTime::UNIX_EPOCH,
            last_renewed_at: stored_step(1),
            created_at: stored,
            updated_at: stored_step(2),
        },
        "released at {given}"
    );

    // A takeover by the contender writes its own values under the next generation and keeps
    // the creation time.
    assert_eq!(
        acquire(contender, "node-b", step(3), 60).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    assert_eq!(
        stored_lease(reader).await,
        StoredLease {
            owner_id: owner("node-b").to_string(),
            generation: 2,
            expires_at: stored_step(3) + chrono::Duration::seconds(60),
            last_renewed_at: stored_step(3),
            created_at: stored,
            updated_at: stored_step(3),
        },
        "taken over at {given}"
    );
}

/// The statements of each acquisition, none of which fails (#449). The first reads, then inserts,
/// and nothing follows the insert (#211): any statement after it could fail while the lease is
/// already held; `interleavings` shows such a failure is reported, this shows none is issued. A
/// takeover reads and updates. A standby, repeated every few seconds, is one read.
pub(super) async fn acquisitions_run_the_fewest_statements(backend: Backend) {
    use aster_forge_db::DbQueryKind::{Insert, Select, Update};
    use aster_forge_db::testing::statement_log::LoggedStatement::Succeeded;
    use aster_forge_db::testing::statement_log::StatementLog;

    let (database, db) = backend.open().await;
    migrate_runtime(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    let log = std::sync::Arc::new(StatementLog::default());
    let handles = recorded_connection(&database, log.clone()).await;
    let store = store_on(handles.writer()).await;
    let later = start() + chrono::Duration::minutes(5);
    for (case, owner_id, at, expected, statements) in [
        (
            "the first acquisition",
            "node-a",
            start(),
            RuntimeLeaseAcquire::Acquired { generation: 1 },
            [Succeeded(Select), Succeeded(Insert)].as_slice(),
        ),
        (
            "a takeover",
            "node-b",
            later,
            RuntimeLeaseAcquire::Acquired { generation: 2 },
            &[Succeeded(Select), Succeeded(Update)],
        ),
        (
            "a standby",
            "node-a",
            later,
            standby("node-b", 2, claimed_until(later)),
            &[Succeeded(Select)],
        ),
    ] {
        log.clear();
        assert_eq!(
            acquire(&store, owner_id, at, TTL_SECS).await,
            expected,
            "{case}"
        );
        assert_eq!(log.take(), statements, "{case}");
    }
    handles.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A zero TTL stores the store's own reading as the expiry, so a direct caller's acquisition or
/// renewal is immediately takeoverable at that reading; `renew` still answers `Applied` while the
/// fence holds. The supervisor substitutes `DEFAULT_RUNTIME_LEASE_TTL` for zero instead.
pub(super) async fn zero_ttl_is_immediately_takeoverable(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let contender_db = second_connection(&database).await;
    let contender = store_on(&contender_db).await;

    store.clock.set(start());
    assert_eq!(
        store
            .store
            .try_acquire(RuntimeLeaseClaim {
                lease_id: &LEASE_ID,
                owner_id: &owner("node-a"),
                ttl: std::time::Duration::ZERO,
            })
            .await
            .expect("acquire"),
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    assert_eq!(stored_lease(&db).await.expires_at, start());
    // `expires_at <= now`: another owner takes over at the same reading.
    assert_eq!(
        acquire(&contender, "node-b", start(), 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );

    // A zero-TTL renewal is applied, stores the reading, and leaves the lease immediately
    // takeoverable again.
    contender.clock.set(start());
    assert_eq!(
        contender
            .store
            .renew(&fence("node-b", 2), std::time::Duration::ZERO)
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    assert_eq!(stored_lease(&db).await.expires_at, start());
    assert_eq!(
        acquire(&store, "node-a", start(), 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 3 }
    );

    contender_db.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
