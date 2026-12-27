//! Recovery codes, account deletion and transactions around checks.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

/// Codes are used at most once, only for their account, in any input form; replacing them
/// invalidates the old set.
pub(super) async fn recovery_codes_are_single_use_and_per_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    let codes = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<10>()))
    .expect("codes");
    let codes: Vec<String> = codes.codes().into_iter().map(str::to_owned).collect();
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        10
    );

    assert_eq!(
        use_code(&db, &store, BOB, &budget, &codes[0]).await,
        SecondFactorOutcome::Rejected,
        "never for another account"
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, &codes[0]).await,
        SecondFactorOutcome::Accepted
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, &codes[0]).await,
        SecondFactorOutcome::Rejected,
        "at most once"
    );
    let typed = codes[1].to_lowercase().replace('-', " ");
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, &typed).await,
        SecondFactorOutcome::Accepted
    );
    for malformed in ["", "not-a-code", "ABCD-EFGH-2345-678"] {
        assert_eq!(
            use_code(&db, &store, ALICE, &budget, malformed).await,
            SecondFactorOutcome::Rejected
        );
    }
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        8
    );

    let fresh = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<32>()))
    .expect("codes");
    assert_eq!(fresh.codes().len(), 32);
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, &codes[2]).await,
        SecondFactorOutcome::Rejected,
        "replaced"
    );
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        32
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The smallest and the largest [`RecoveryCodeCount`] issue and store exactly that many codes.
/// A count outside 1 to 32 is not a `RecoveryCodeCount`, so it never reaches the store.
pub(super) async fn recovery_code_counts_are_1_to_32(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let all = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<32>()))
    .expect("codes");
    assert_eq!(all.codes().len(), 32);
    assert_eq!(recovery_rows(&db, ALICE).await.len(), 32);
    let one = enrol!(store, &db, BOB, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<1>()))
    .expect("one");
    assert_eq!(one.codes().len(), 1);
    assert_eq!(recovery_rows(&db, BOB).await.len(), 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Concurrent uses of one recovery code, each in its own transaction on its own connection:
/// exactly one succeeds.
pub(super) async fn concurrent_recovery_code_use_has_one_winner(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let codes = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<3>()))
    .expect("codes");
    exactly_one_winner(&database, &db, &store, codes.codes()[0], |code| {
        SecondFactorInput::RecoveryCode(code)
    })
    .await;
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        2
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A replacement of one account's recovery codes, its transaction still open, holds nothing of
/// another account's: on `PostgreSQL` and `MySQL`, with short lock waits, the other account's
/// first replacement doesn't wait for it, whether its id is above the replacing account's or
/// below. The old codes go by primary key in key order (#543), so on `MySQL` no scan of the
/// account index locks the gap after the replacing account's entries (an id above) or before its
/// first entry (an id below), where the other account's codes go.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_replacement_holds_no_other_accounts_codes(backend: Backend) {
    beside(backend, Holding::Replacement, ALICE, BOB).await;
    beside(backend, Holding::Replacement, BOB, ALICE).await;
}

/// An account's deletion (`delete_account_in`), its transaction still open, holds nothing of
/// another account's, as a replacement doesn't: its codes too go by primary key in key order
/// (#543).
#[cfg(feature = "database-container-tests")]
pub(super) async fn an_account_deletion_holds_no_other_accounts_codes(backend: Backend) {
    beside(backend, Holding::Deletion, ALICE, BOB).await;
    beside(backend, Holding::Deletion, BOB, ALICE).await;
}

/// What the holding transaction does to its account's codes before it waits.
#[cfg(feature = "database-container-tests")]
#[derive(Clone, Copy, Debug)]
enum Holding {
    /// Replaces them (`replace_recovery_codes_in`).
    Replacement,
    /// Deletes the account's factors (`delete_account_in`).
    Deletion,
}

/// `holding` acts on its codes and keeps its transaction open while `other` replaces its first
/// ones: `other`'s replacement must not wait.
#[cfg(feature = "database-container-tests")]
async fn beside(backend: Backend, action: Holding, holding: AccountId, other: AccountId) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, TestClock::at(T0)).await;
    let first = enrol!(store, &db, holding, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<4>()))
    .expect("the holding account's first codes");
    assert_eq!(first.codes().len(), 4);
    let mut connections = independent_connections(&database, 2).await;
    let contender = connections.pop().expect("contender");
    let holder = connections.pop().expect("holder");
    aster_forge_db::testing::lock_wait::short_lock_waits(&contender)
        .await
        .expect("short lock waits");
    let (replaced, replaced_rx) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let holdings = async {
        enrol!(store, &holder, holding, |held| async {
            let left = match action {
                Holding::Replacement => store
                    .replace_recovery_codes_in(held, RecoveryCodeCount::new::<4>())
                    .await?
                    .codes()
                    .len(),
                Holding::Deletion => {
                    let held = held.advance::<Mfa>();
                    let removed = store.delete_account_in(held.auth()).await?;
                    assert_eq!(removed.recovery_codes, 4, "{action:?}");
                    0
                }
            };
            replaced.send(()).expect("the contender waits for it");
            released.await.expect("released");
            Ok::<_, MfaStoreError>(left)
        })
    };
    let others = async {
        replaced_rx
            .await
            .expect("the holding account replaced its codes");
        // Decide with the holding transaction open, assert after it ended: a panic with it open
        // would leave its locks to the test database's teardown.
        let others = enrol!(store, &contender, other, |held| store
            .replace_recovery_codes_in(held, RecoveryCodeCount::new::<4>()));
        release.send(()).expect("the holding transaction waits");
        others
    };
    let (holdings, others) = tokio::join!(holdings, others);
    let holdings = holdings.expect("the holding replacement commits");
    let others = others.unwrap_or_else(|error| {
        panic!(
            "account {other}'s replacement waited for account {holding}'s open {action:?}: {error:?}"
        )
    });
    let left = match action {
        Holding::Replacement => 4,
        Holding::Deletion => 0,
    };
    assert_eq!((holdings, others.codes().len()), (left, 4), "{action:?}");
    assert_eq!(recovery_rows(&db, holding).await.len(), left, "{action:?}");
    assert_eq!(recovery_rows(&db, other).await.len(), 4, "the other's set");
    contender.close().await.expect("close");
    holder.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Deleting an account's factors removes its rows only.
pub(super) async fn deleting_an_account_removes_its_factors_only(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    for account in [ALICE, BOB] {
        enrol(&db, &store, account, &clock).await;
        let codes = enrol!(store, &db, account, |held| store
            .replace_recovery_codes_in(held, RecoveryCodeCount::new::<4>()))
        .expect("codes");
        assert_eq!(codes.codes().len(), 4);
    }
    assert_eq!(
        in_txn!(store, &db, ALICE, |auth| store.delete_account_in(auth)).expect("delete"),
        MfaRemoval {
            totp_factor: true,
            recovery_codes: 4,
            #[cfg(feature = "legacy-recovery-codes")]
            legacy_recovery_codes: 0,
        }
    );
    assert_eq!(
        store.status(ALICE).await.expect("status"),
        MfaStatus {
            totp_enabled_at: None,
            totp_enrollment_staged: false,
            recovery_codes_remaining: 0
        }
    );
    let bob = store.status(BOB).await.expect("status");
    assert!(bob.totp_enabled_at.is_some());
    assert_eq!(bob.recovery_codes_remaining, 4);
    assert_eq!(
        in_txn!(store, &db, ALICE, |auth| store.delete_account_in(auth)).expect("delete again"),
        MfaRemoval {
            totp_factor: false,
            recovery_codes: 0,
            #[cfg(feature = "legacy-recovery-codes")]
            legacy_recovery_codes: 0,
        }
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A rolled-back transaction spends nothing: the product's flow and the spent code commit
/// together or not at all.
pub(super) async fn a_rolled_back_check_spends_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    let secret = enrol(&db, &store, ALICE, &clock).await;
    let codes = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<2>()))
    .expect("codes");
    clock.set(T0 + 2 * STEP);
    let code = code_at(&secret, clock.now());
    // Each check succeeds, then the product's own step fails: the callback's error rolls back.
    let first = one_factor(&db, &store, ALICE).await;
    for input in [
        SecondFactorInput::Totp(&code),
        SecondFactorInput::RecoveryCode(codes.codes()[0]),
    ] {
        let error = with_transaction(&AuthConnection::new(&db), async |auth| {
            assert_eq!(
                check_in(&store, auth, &first, &budget, input).await?,
                SecondFactorOutcome::Accepted
            );
            Err::<(), _>(MfaStoreError::Clock(
                aster_forge_utils::time::TimestampProblem::AfterYear9999,
            ))
        })
        .await
        .expect_err("rolled back");
        assert!(matches!(error, MfaStoreError::Clock(_)), "{error:?}");
    }
    assert_eq!(
        verify(&db, &store, ALICE, &budget, &code).await,
        SecondFactorOutcome::Accepted
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, codes.codes()[0]).await,
        SecondFactorOutcome::Accepted
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `with_transaction` over an `AuthConnection`: the callback gets the witness, never the raw transaction; its `Ok`
/// commits what it spent, and an error rolls it back.
pub(super) async fn auth_transactions_commit_or_roll_back(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    adopt_fixed(&db, &store, ALICE).await;
    let codes = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<2>()))
    .expect("codes");
    let recovery = codes.codes()[0].to_owned();
    clock.set(T0 + 2 * STEP);
    let code = raw_code_at(FIXED, clock.now());

    let first = one_factor(&db, &store, ALICE).await;
    let outcome = with_transaction(&AuthConnection::new(&db), async |auth| {
        check_in(
            &store,
            auth,
            &first,
            &budget,
            SecondFactorInput::Totp(&code),
        )
        .await
    })
    .await
    .expect("committed");
    assert_eq!(outcome, SecondFactorOutcome::Accepted);
    assert_eq!(
        verify(&db, &store, ALICE, &budget, &code).await,
        SecondFactorOutcome::Rejected,
        "the committed step is spent"
    );

    let error = with_transaction(&AuthConnection::new(&db), async |auth| {
        let used = check_in(
            &store,
            auth,
            &first,
            &budget,
            SecondFactorInput::RecoveryCode(&recovery),
        )
        .await?;
        assert_eq!(used, SecondFactorOutcome::Accepted);
        // A later failure: the transaction rolls back.
        Err::<(), _>(MfaStoreError::Clock(
            aster_forge_utils::time::TimestampProblem::AfterYear9999,
        ))
    })
    .await
    .expect_err("the callback failed");
    assert!(matches!(error, MfaStoreError::Clock(_)), "{error:?}");
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, &recovery).await,
        SecondFactorOutcome::Accepted,
        "the rolled-back use spent nothing"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
