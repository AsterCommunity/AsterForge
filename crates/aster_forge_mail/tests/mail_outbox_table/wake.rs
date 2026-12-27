//! The commit-boundary wake (#1010): `create_in` arms the transaction's `MailOutboxWake`, and
//! the boundary notifies the dispatcher only when the outcome may have committed.
//!
//! An armed wake notifies for an unknown outcome too, and one unarmed by any create notifies
//! nothing; the transaction boundary tests cover committed, rolled-back and failed creates, and
//! the `PostgreSQL` test covers a real lost `COMMIT`.

use aster_forge_db::transaction::{
    TransactionEffects, TransactionOutcome, with_transaction_effects,
};

use super::*;

/// An unarmed wake notifies nothing, even for a committed outcome.
pub(super) async fn an_unarmed_wake_does_not_notify(backend: Backend) {
    let (database, db) = backend.open().await;
    let wakeup = aster_forge_tasks::TaskWakeup::default();
    let mut observer = wakeup.observe();
    TransactionEffects::finish(MailOutboxWake::new(wakeup), TransactionOutcome::Committed).await;
    assert!(!observer.take(), "an unarmed wake notifies nothing");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A create committed through `with_transaction_effects` wakes the dispatcher, including an
/// idempotent retry (`AlreadyPresent`); a create whose transaction rolled back notifies nothing.
pub(super) async fn a_committed_create_wakes_and_a_rollback_does_not(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let wakeup = aster_forge_tasks::TaskWakeup::default();
    let mut observer = wakeup.observe();
    let mail = request("committed@example.com");

    let first = with_transaction_effects(
        &db,
        MailOutboxWake::new(wakeup.clone()),
        async |txn, wake| store.create_in(txn, mail.clone(), wake).await,
    )
    .await
    .expect("commit");
    assert!(matches!(first, MailOutboxCreateOutcome::Created(_)));
    assert!(observer.take(), "the committed create woke the dispatcher");

    let again = with_transaction_effects(
        &db,
        MailOutboxWake::new(wakeup.clone()),
        async |txn, wake| store.create_in(txn, mail.clone(), wake).await,
    )
    .await
    .expect("commit");
    assert!(matches!(again, MailOutboxCreateOutcome::AlreadyPresent(_)));
    assert!(
        observer.take(),
        "an already present create still wakes the dispatcher"
    );
    assert_eq!(count_rows(&db, TABLE).await, 1);

    let rolled_back = with_transaction_effects(
        &db,
        MailOutboxWake::new(wakeup.clone()),
        async |txn, wake| {
            let _queued = store
                .create_in(txn, request("rolled-back@example.com"), wake)
                .await?;
            Err::<(), Box<dyn std::error::Error + Send + Sync>>("product refused".into())
        },
    )
    .await;
    assert!(rolled_back.is_err(), "the transaction rolled back");
    assert!(!observer.take(), "a rolled-back create notifies nothing");
    assert_eq!(count_rows(&db, TABLE).await, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An armed wake notifies for an unknown commit outcome (matching `may_have_committed`), and
/// arming alone notifies nothing until the boundary finishes.
pub(super) async fn an_armed_wake_notifies_for_an_unknown_outcome(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let wakeup = aster_forge_tasks::TaskWakeup::default();
    let mut observer = wakeup.observe();
    let mut wake = MailOutboxWake::new(wakeup);
    let txn = transaction::begin_write(&db).await.expect("begin");
    let _created = store
        .create_in(&txn, request("unknown-outcome@example.com"), &mut wake)
        .await
        .expect("create");
    transaction::rollback(txn).await.expect("rollback");
    assert!(!observer.take(), "arming before finish notifies nothing");
    TransactionEffects::finish(wake, TransactionOutcome::CommitOutcomeUnknown).await;
    assert!(
        observer.take(),
        "an armed wake notifies for an unknown commit outcome"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A `create_in` that failed arms nothing: the transaction still commits, and the wake stays
/// silent.
pub(super) async fn a_failed_create_does_not_arm_the_wake(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let wakeup = aster_forge_tasks::TaskWakeup::default();
    let mut observer = wakeup.observe();
    let invalid = MailOutboxCreate {
        idempotency_key: String::new(),
        ..request("invalid@example.com")
    };

    with_transaction_effects(&db, MailOutboxWake::new(wakeup), async |txn, wake| {
        let error = store
            .create_in(txn, invalid, wake)
            .await
            .expect_err("an empty key is refused");
        assert!(matches!(
            error,
            MailOutboxStoreError::InvalidIdempotencyKey(_)
        ));
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await
    .expect("the transaction commits with nothing written");
    assert!(
        !observer.take(),
        "a failed create arms nothing, even when the transaction commits"
    );
    assert_eq!(count_rows(&db, TABLE).await, 0);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A commit whose outcome is unknown wakes the dispatcher, matching the outbox contract.
#[cfg(feature = "database-container-tests")]
pub(super) async fn an_unknown_commit_outcome_wakes(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let wakeup = aster_forge_tasks::TaskWakeup::default();
    let mut observer = wakeup.observe();

    let result = with_transaction_effects(&db, MailOutboxWake::new(wakeup), async |txn, wake| {
        let created = store
            .create_in(txn, request("unknown@example.com"), wake)
            .await?;
        aster_forge_db::testing::commit_failure::fail_commit(txn).await?;
        Ok::<_, MailOutboxStoreError>(created)
    })
    .await;
    assert!(result.is_err(), "the commit outcome is unknown");
    assert!(
        observer.take(),
        "an unknown commit outcome wakes the dispatcher"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
