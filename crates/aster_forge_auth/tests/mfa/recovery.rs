//! Recovery codes, account deletion and transactions around checks.

use super::*;

/// Codes are used at most once, only for their account, in any input form; replacing them
/// invalidates the old set.
pub(super) async fn recovery_codes_are_single_use_and_per_account(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    let codes = in_txn!(&db, ALICE, |auth| store
        .replace_recovery_codes_in(&auth, 10))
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

    let fresh = in_txn!(&db, ALICE, |auth| store
        .replace_recovery_codes_in(&auth, MAX_RECOVERY_CODES))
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

/// Counts are 1 to 32; a refused count changes nothing: after each refused request the
/// account's code rows (hash and whether used) are exactly the ones before it.
pub(super) async fn recovery_code_counts_are_1_to_32(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let all = in_txn!(&db, ALICE, |auth| store
        .replace_recovery_codes_in(&auth, MAX_RECOVERY_CODES))
    .expect("codes");
    assert_eq!(all.codes().len(), 32);
    let before = recovery_rows(&db, ALICE).await;
    assert_eq!(before.len(), 32);
    for count in [0, MAX_RECOVERY_CODES + 1] {
        let error = committed!(&db, ALICE, |auth| store
            .replace_recovery_codes_in(&auth, count))
        .expect_err("count out of range");
        assert!(
            matches!(
                error,
                MfaStoreError::InvalidEntry {
                    field: MfaField::RecoveryCodeCount,
                    problem: MfaFieldProblem::OutOfRange { min: 1, max: 32 }
                }
            ),
            "{error:?}"
        );
        assert_eq!(
            recovery_rows(&db, ALICE).await,
            before,
            "count {count}: the codes are unchanged"
        );
    }
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        32,
        "a refused count changes nothing"
    );
    let one = in_txn!(&db, BOB, |auth| store.replace_recovery_codes_in(&auth, 1)).expect("one");
    assert_eq!(one.codes().len(), 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Concurrent uses of one recovery code, each in its own transaction on its own connection:
/// exactly one succeeds.
pub(super) async fn concurrent_recovery_code_use_has_one_winner(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let codes =
        in_txn!(&db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 3)).expect("codes");
    exactly_one_winner(&database, &db, &store, codes.codes()[0], true).await;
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

/// Deleting an account's factors removes its rows only.
pub(super) async fn deleting_an_account_removes_its_factors_only(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    for account in [ALICE, BOB] {
        enrol(&db, &store, account, &clock).await;
        let codes = in_txn!(&db, account, |auth| store
            .replace_recovery_codes_in(&auth, 4))
        .expect("codes");
        assert_eq!(codes.codes().len(), 4);
    }
    assert_eq!(
        in_txn!(&db, ALICE, |auth| store.delete_account_in(&auth)).expect("delete"),
        MfaRemoval {
            totp_factor: true,
            recovery_codes: 4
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
        in_txn!(&db, ALICE, |auth| store.delete_account_in(&auth)).expect("delete again"),
        MfaRemoval {
            totp_factor: false,
            recovery_codes: 0
        }
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A rolled-back transaction spends nothing: the product's flow and the spent code commit
/// together or not at all.
pub(super) async fn a_rolled_back_check_spends_nothing(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    let secret = enrol(&db, &store, ALICE, &clock).await;
    let codes =
        in_txn!(&db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 2)).expect("codes");
    clock.set(T0 + 2 * STEP);
    let code = code_at(&secret, clock.now());
    // Both checks succeed, then the product's own step fails: the callback's error rolls back.
    let error = with_auth_transaction(&db, async |auth| {
        let auth = auth.account_locked(ALICE).advance::<Mfa>();
        assert_eq!(
            store.verify_totp_in(&auth, &budget, &code).await?,
            SecondFactorOutcome::Accepted
        );
        assert_eq!(
            store
                .use_recovery_code_in(&auth, &budget, codes.codes()[0])
                .await?,
            SecondFactorOutcome::Accepted
        );
        Err::<(), _>(MfaStoreError::Clock)
    })
    .await
    .expect_err("rolled back");
    assert!(matches!(error, MfaStoreError::Clock), "{error:?}");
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

/// `with_auth_transaction`: the callback gets the witness, never the raw transaction; its `Ok`
/// commits what it spent, and an error rolls it back.
pub(super) async fn with_auth_transaction_commits_or_rolls_back(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    adopt_fixed(&db, &store, ALICE).await;
    let codes =
        in_txn!(&db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 2)).expect("codes");
    let recovery = codes.codes()[0].to_owned();
    clock.set(T0 + 2 * STEP);
    let code = raw_code_at(FIXED, clock.now());

    let outcome = with_auth_transaction(&db, async |auth| {
        let mfa = auth.account_locked(ALICE).advance::<Mfa>();
        let outcome = store.verify_totp_in(&mfa, &budget, &code).await?;
        Ok::<_, MfaStoreError>(outcome)
    })
    .await
    .expect("committed");
    assert_eq!(outcome, SecondFactorOutcome::Accepted);
    assert_eq!(
        verify(&db, &store, ALICE, &budget, &code).await,
        SecondFactorOutcome::Rejected,
        "the committed step is spent"
    );

    let error = with_auth_transaction(&db, async |auth| {
        let mfa = auth.account_locked(ALICE).advance::<Mfa>();
        let used = store.use_recovery_code_in(&mfa, &budget, &recovery).await?;
        assert_eq!(used, SecondFactorOutcome::Accepted);
        // A later failure: the transaction rolls back.
        Err::<(), _>(MfaStoreError::Clock)
    })
    .await
    .expect_err("the callback failed");
    assert!(matches!(error, MfaStoreError::Clock), "{error:?}");
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, &recovery).await,
        SecondFactorOutcome::Accepted,
        "the rolled-back use spent nothing"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
