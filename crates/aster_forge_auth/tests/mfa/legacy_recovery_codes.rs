//! The product's legacy recovery codes (feature `legacy-recovery-codes`): Forge's own codes come
//! first; a code they do not have reaches the product's hook after the budget and the locks, and
//! a matched legacy row is consumed once; replacing the codes or removing the factors deletes
//! the legacy rows in the same transaction.

use std::sync::atomic::Ordering;

use aster_forge_auth::mfa::MfaStoreError;
use aster_forge_db::transaction::with_transaction;

use super::legacy_support::{
    LegacyCodes, LegacyFailed, create_legacy, insert_legacy, legacy_unused, seed_legacy,
};
use super::*;

/// The stores with the product's legacy hook installed on the MFA store.
async fn hooked_store(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
    legacy: LegacyCodes,
) -> Stores {
    let mut stores = ready_store(db, clock).await;
    stores.mfa = stores.mfa.clone().with_legacy_recovery_codes(legacy);
    stores
}

/// A legacy code completes once and not twice; a wrong one never matches another account's.
pub(super) async fn a_legacy_code_completes_once_and_not_twice(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let legacy = LegacyCodes::default();
    let store = hooked_store(&db, clock.clone(), legacy.clone()).await;
    seed_legacy(&db, &[(ALICE, "LEGACYCODE0001"), (BOB, "LEGACYCODE0002")]).await;
    let budget = ample().await;

    assert_eq!(
        use_code(&db, &store, ALICE, &budget, "LÉGACYCODE0001").await,
        SecondFactorOutcome::Rejected,
        "a code differing outside ASCII never matches the product's stored code"
    );
    assert_eq!(legacy.verify_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        legacy_unused(&db, ALICE).await,
        1,
        "the accented input consumed nothing"
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, "legacy-code-0001").await,
        SecondFactorOutcome::Accepted,
        "the product's legacy code completes as one of Forge's does"
    );
    assert_eq!(legacy.verify_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        legacy_unused(&db, ALICE).await,
        0,
        "the matched row is consumed"
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, "legacy-code-0001").await,
        SecondFactorOutcome::Rejected,
        "a legacy code is used at most once"
    );
    assert_eq!(legacy.verify_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, "legacy-code-0002").await,
        SecondFactorOutcome::Rejected,
        "another account's legacy code never matches"
    );
    assert_eq!(
        legacy_unused(&db, BOB).await,
        1,
        "the other account's row stays unused"
    );
    assert_eq!(
        use_code(&db, &store, BOB, &budget, "legacy-code-0002").await,
        SecondFactorOutcome::Accepted
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A wrong legacy code takes the budget's attempt; over the budget the hook is not asked.
pub(super) async fn a_wrong_legacy_code_takes_budget(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let legacy = LegacyCodes::default();
    let store = hooked_store(&db, clock.clone(), legacy.clone()).await;
    seed_legacy(&db, &[(ALICE, "LEGACYCODE0003")]).await;
    let budget = budget_on(
        memory(),
        &clock,
        1,
        60,
        "com.example.test.mfa-legacy-budget",
    )
    .await;

    assert_eq!(
        use_code(&db, &store, ALICE, &budget, "WRONG-CODE-0000").await,
        SecondFactorOutcome::Rejected
    );
    assert_eq!(
        legacy.verify_calls.load(Ordering::SeqCst),
        1,
        "the hook judged the wrong code"
    );
    assert!(
        matches!(
            use_code(&db, &store, ALICE, &budget, "LEGACYCODE0003").await,
            SecondFactorOutcome::Limited { .. }
        ),
        "the wrong legacy code took the attempt"
    );
    assert_eq!(
        legacy.verify_calls.load(Ordering::SeqCst),
        1,
        "over the budget the hook is not called"
    );
    assert_eq!(legacy_unused(&db, ALICE).await, 1, "nothing was consumed");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Forge's own recovery code is asked of Forge's table first: a legacy row with the same text is
/// never reached. Replacing the codes deletes the account's legacy codes only.
pub(super) async fn forge_codes_come_first_and_regenerating_deletes_the_legacy_codes(
    backend: Backend,
) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let legacy = LegacyCodes::default();
    let store = hooked_store(&db, clock.clone(), legacy.clone()).await;
    let budget = ample().await;
    create_legacy(&db).await;
    insert_legacy(&db, 1, ALICE, "LEGACYCODE0004").await;
    insert_legacy(&db, 2, BOB, "LEGACYCODE0005").await;
    let codes = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<2>()))
    .expect("codes");
    let forge_code = codes.codes()[0].to_owned();
    assert_eq!(
        legacy.delete_calls.load(Ordering::SeqCst),
        1,
        "replacing the codes deletes the account's legacy codes"
    );
    assert_eq!(
        legacy_unused(&db, ALICE).await,
        0,
        "the account's legacy codes went"
    );
    assert_eq!(
        legacy_unused(&db, BOB).await,
        1,
        "another account's legacy code stays"
    );
    insert_legacy(&db, 3, ALICE, &forge_code).await;
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, &forge_code).await,
        SecondFactorOutcome::Accepted
    );
    assert_eq!(
        legacy.verify_calls.load(Ordering::SeqCst),
        0,
        "Forge's own code never reaches the hook"
    );
    assert_eq!(
        legacy_unused(&db, ALICE).await,
        1,
        "the same text as a legacy code stays unused"
    );

    let fresh = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<2>()))
    .expect("codes");
    assert_eq!(legacy.delete_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        legacy_unused(&db, ALICE).await,
        0,
        "regenerating deletes the account's legacy codes"
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, "LEGACYCODE0004").await,
        SecondFactorOutcome::Rejected
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, fresh.codes()[0]).await,
        SecondFactorOutcome::Accepted,
        "the new Forge codes work"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A second-factor reset (an administrator's removal, an account's deletion) deletes the legacy
/// codes and counts them as removed.
pub(super) async fn a_second_factor_reset_deletes_the_legacy_codes(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let legacy = LegacyCodes::default();
    let store = hooked_store(&db, clock.clone(), legacy.clone()).await;
    seed_legacy(&db, &[(ALICE, "LEGACYCODE0006"), (ALICE, "LEGACYCODE0007")]).await;

    let removed = in_txn!(store, &db, ALICE, |auth| store.delete_account_in(auth)).expect("reset");
    assert_eq!(removed.legacy_recovery_codes, 2);
    assert_eq!(legacy_unused(&db, ALICE).await, 0);
    let again =
        in_txn!(store, &db, ALICE, |auth| store.delete_account_in(auth)).expect("nothing left");
    assert_eq!(again.legacy_recovery_codes, 0, "the reset is idempotent");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A failing hook fails the operation with the product's error, and the transaction rolls back:
/// a failed replacement keeps Forge's old codes.
pub(super) async fn a_failing_hook_rolls_back(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let legacy = LegacyCodes::default();
    let store = hooked_store(&db, clock.clone(), legacy.clone()).await;
    create_legacy(&db).await;
    let budget = ample().await;
    let codes = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<2>()))
    .expect("codes");
    let first = codes.codes()[0].to_owned();
    insert_legacy(&db, 1, ALICE, "LEGACYCODE0008").await;

    legacy.fail_verify.store(true, Ordering::SeqCst);
    let error = check(
        &db,
        &store,
        ALICE,
        &budget,
        SecondFactorInput::RecoveryCode("legacy-code-0008"),
    )
    .await
    .expect_err("the hook fails");
    assert!(
        matches!(&error, MfaStoreError::LegacyRecoveryCodes(inner) if inner.is::<LegacyFailed>()),
        "{error:?}"
    );
    assert_eq!(
        legacy_unused(&db, ALICE).await,
        1,
        "the failed check consumed nothing"
    );

    legacy.fail_delete.store(true, Ordering::SeqCst);
    let error = with_transaction(&AuthConnection::new(&db), async |auth| {
        let held = hold(&store.accounts, auth, ALICE).await;
        store
            .replace_recovery_codes_in(held, RecoveryCodeCount::new::<3>())
            .await
    })
    .await
    .expect_err("the hook fails");
    assert!(
        matches!(&error, MfaStoreError::LegacyRecoveryCodes(inner) if inner.is::<LegacyFailed>()),
        "{error:?}"
    );
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        2,
        "the replacement rolled back"
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, &first).await,
        SecondFactorOutcome::Accepted,
        "Forge's old code still works"
    );
    assert_eq!(
        legacy_unused(&db, ALICE).await,
        1,
        "the failed replacement deleted no legacy code"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
