//! Stored values and the insert (#211): timestamps as a fresh read sees them, and the first
//! acquisition as exactly one insert.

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

        // The first acquisition: one insert.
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
    assert!(
        store
            .renew(&fence("node-a", 1), step(1), step(1) + ttl)
            .await
            .expect("renew")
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

/// Records the kind of every query a connection runs.
#[derive(Default)]
struct QueryLog(std::sync::Mutex<Vec<aster_forge_db::DbQueryKind>>);

impl QueryLog {
    fn take(&self) -> Vec<aster_forge_db::DbQueryKind> {
        std::mem::take(&mut *self.0.lock().expect("query log"))
    }
}

impl aster_forge_db::DbMetricsRecorder for QueryLog {
    fn enabled(&self) -> bool {
        true
    }

    fn record_db_query(&self, metric: &aster_forge_db::DbQueryMetric) {
        self.0.lock().expect("query log").push(metric.kind);
    }
}

/// The first acquisition of a lease is exactly one `INSERT` on the store's connection: no read
/// before it and none after it (#211). Any statement after the insert could fail while the lease
/// is already held; `interleavings` shows such a failure is reported, this shows none is
/// issued, wherever it would sit relative to the test hook.
pub(super) async fn the_first_acquisition_is_exactly_one_insert(backend: Backend) {
    use aster_forge_db::DbQueryKind;

    let (database, db) = backend.open().await;
    migrate_runtime(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    let log = std::sync::Arc::new(QueryLog::default());
    let handles = recorded_connection(&database, log.clone()).await;
    let store = store_on(handles.writer()).await;
    log.take();
    assert_eq!(
        acquire(&store, "node-a", start(), 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    assert_eq!(log.take(), [DbQueryKind::Insert], "the first acquisition");
    // A takeover is not a first acquisition: it reads the row, then updates it.
    let later = start() + chrono::Duration::minutes(5);
    assert_eq!(
        acquire(&store, "node-b", later, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    let takeover = log.take();
    assert_eq!(takeover.first(), Some(&DbQueryKind::Insert), "{takeover:?}");
    assert!(takeover.contains(&DbQueryKind::Update), "{takeover:?}");
    handles.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
