//! A second writer waits on the locked key and reads the committed value.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// Asserts that a connection with short lock waits cannot lock [`LOCKED_KEY`] now: the attempt
/// contends (`assert_contends`: a retryable lock timeout). Returns whether the attempt's
/// transaction began: on `SQLite` it does not (the wait is at `BEGIN IMMEDIATE`), on `PostgreSQL`
/// and `MySQL` it does (the wait is at the row lock).
async fn assert_locked_out(probe: &DatabaseConnection, store: &SystemConfigStore) -> bool {
    let began = std::sync::atomic::AtomicBool::new(false);
    assert_contends(
        with_transaction(probe, async |txn| {
            began.store(true, std::sync::atomic::Ordering::SeqCst);
            store
                .lock_key_in(txn, LOCKED_KEY)
                .await
                .map(aster_forge_db::lock::Locked::into_row)
        }),
        |error| match error {
            SystemConfigStoreError::Database(error) => Some(error),
            _ => None,
        },
    )
    .await;
    began.load(std::sync::atomic::Ordering::SeqCst)
}

/// Locks `LOCKED_KEY` in a transaction on `db`, in a task of its own (another process, in
/// effect): once locked it signals `locked`, waits for `release`, writes `write` if given, and
/// commits. Returns the row it locked.
fn spawn_holder(
    db: DatabaseConnection,
    store: SystemConfigStore,
    write: Option<&'static str>,
    locked: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<Result<SystemConfigEntry, SystemConfigStoreError>> {
    tokio::spawn(async move {
        with_transaction(&db, async |txn| {
            let seen = store.lock_key_in(txn, LOCKED_KEY).await?;
            locked.send(()).expect("the test waits for the lock");
            release.await.expect("the test releases the holder");
            if let Some(value) = write {
                store
                    .upsert_in(txn, upsert(&seed_value(LOCKED_KEY, value)))
                    .await?;
            }
            Ok(seen.into_row())
        })
        .await
    })
}

/// A holder locks the key and, before it commits, writes the value its decision produced. A
/// contender on another connection that locks the same key gets the committed value once the
/// holder commits, never the one the holder replaced, and a contender with short lock waits
/// fails with a retryable lock timeout while the holder is open.
///
/// Where the contender waits differs. `PostgreSQL` and `MySQL` wait at the row lock
/// (`FOR UPDATE`): the contender's transaction begins, and the server shows it waiting until the
/// holder commits. `SQLite` has no row locks and serializes writers at `BEGIN IMMEDIATE`: the
/// short-timeout contender gives up before its transaction begins, which is the deterministic
/// signal; the waiting contender's busy wait is not observable, so there the test only checks
/// what it reads after the commit.
pub(super) async fn a_second_holder_waits_and_reads_the_committed_value(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    store
        .upsert(upsert(&seed_value(LOCKED_KEY, "before")))
        .await
        .expect("row");
    let second = second_connection(&database).await;
    let impatient = second_connection(&database).await;
    short_lock_waits(&impatient)
        .await
        .expect("short lock waits");
    let (locked_tx, locked) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let holder = spawn_holder(
        db.clone(),
        store.clone(),
        Some("decided by the holder"),
        locked_tx,
        release_rx,
    );
    let contender = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        locked.await.expect("the holder locked");
        let began = assert_locked_out(&impatient, &store).await;
        let session = Session::of(&second).await.expect("session");
        assert_eq!(
            began,
            session.is_some(),
            "SQLite waits at BEGIN, the other backends at the row lock"
        );
        let attempt = with_transaction(&second, async |txn| {
            store
                .lock_key_in(txn, LOCKED_KEY)
                .await
                .map(aster_forge_db::lock::Locked::into_row)
        });
        tokio::pin!(attempt);
        if let Some(session) = session {
            wait_for_lock_waiter(
                &db,
                &[session],
                &mut attempt,
                "the contender locked while the holder held the lock",
            )
            .await;
        }
        release.send(()).expect("the holder waits");
        attempt.await
    })
    .await
    .expect("the contender should finish");
    let holder = tokio::time::timeout(COORDINATION_TIMEOUT, holder)
        .await
        .expect("the holder should finish")
        .expect("holder task");
    assert_eq!(holder.expect("the holder commits").value, "before");
    assert_eq!(
        contender
            .expect("the contender locks after the commit")
            .value,
        "decided by the holder"
    );
    second.close().await.expect("close");
    impatient.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
