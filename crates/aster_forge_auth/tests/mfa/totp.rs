//! TOTP windows, replay, enrolment, re-enrolment, secret binding and key rotation.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// At step `S`: `S ± 2` are rejected, `S − 1`, `S` and `S + 1` accepted in increasing order, and
/// every code of the same or an earlier step than the last accepted one is rejected. The
/// confirming code cannot be replayed at login.
pub(super) async fn totp_window_edges_and_replay(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    // The confirming code (a random secret) is spent: it cannot log in.
    let staged = enrol(&db, &store, BOB, &clock).await;
    assert_eq!(
        verify(&db, &store, BOB, &budget, &code_at(&staged, T0)).await,
        SecondFactorOutcome::Rejected
    );

    adopt_fixed(&db, &store, ALICE).await;
    clock.set(T0 + 10 * STEP + 7);
    let s = clock.now() / STEP;
    let at = |step: i64| raw_code_at(FIXED, step * STEP);
    // With the fixed secret, the codes of S − 3 ..= S + 3 are known to be distinct, so each
    // check below tests exactly the step it names.
    let codes: std::collections::HashSet<String> = (s - 3..=s + 3).map(at).collect();
    assert_eq!(
        codes.len(),
        7,
        "the fixed secret's codes around S are distinct"
    );
    for (step, expected) in [
        (s - 2, SecondFactorOutcome::Rejected),
        (s + 2, SecondFactorOutcome::Rejected),
        (s - 1, SecondFactorOutcome::Accepted),
        (s - 1, SecondFactorOutcome::Rejected), // the same code again
        (s, SecondFactorOutcome::Accepted),
        (s - 1, SecondFactorOutcome::Rejected), // an earlier step
        (s + 1, SecondFactorOutcome::Accepted),
        (s, SecondFactorOutcome::Rejected),
        (s + 1, SecondFactorOutcome::Rejected),
    ] {
        assert_eq!(
            verify(&db, &store, ALICE, &budget, &at(step)).await,
            expected,
            "step {} relative to {s}",
            step - s
        );
    }
    // Spaces inside a code are ignored; malformed and wrong codes are rejected.
    clock.set(T0 + 20 * STEP);
    let spaced: String = at(clock.now() / STEP)
        .chars()
        .flat_map(|digit| [digit, ' '])
        .collect();
    assert_eq!(
        verify(&db, &store, ALICE, &budget, &spaced).await,
        SecondFactorOutcome::Accepted
    );
    clock.set(T0 + 30 * STEP);
    for rejected in [
        String::new(),
        "12345".to_owned(),
        "1234567".to_owned(),
        "12345a".to_owned(),
        wrong_code(FIXED, clock.now()),
    ] {
        assert_eq!(
            verify(&db, &store, ALICE, &budget, &rejected).await,
            SecondFactorOutcome::Rejected,
            "{rejected:?}"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The fixed secret's steps 62 075 368 and 62 075 369 both produce `235522`. Accepted while both
/// are in the window, the code spends the later step, so when the window moves on to
/// 62 075 369 ..= 62 075 371 the same digits are rejected (spending the earlier step would let
/// them in again for 62 075 369).
pub(super) async fn shared_digits_are_not_accepted_again_when_the_window_moves(backend: Backend) {
    const FIRST: i64 = 62_075_368;
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    adopt_fixed(&db, &store, ALICE).await;
    assert_eq!(raw_code_at(FIXED, FIRST * STEP), "235522");
    assert_eq!(raw_code_at(FIXED, (FIRST + 1) * STEP), "235522");
    clock.set(FIRST * STEP + 29);
    assert_eq!(
        verify(&db, &store, ALICE, &budget, "235522").await,
        SecondFactorOutcome::Accepted
    );
    clock.set((FIRST + 2) * STEP);
    assert_eq!(
        verify(&db, &store, ALICE, &budget, "235522").await,
        SecondFactorOutcome::Rejected,
        "replayed for the later step after the window moved"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A staged secret confirms up to 299 s after staging; at exactly 300 s and at 301 s it has
/// expired. No row, no staged secret and a wrong code are all `Rejected`.
pub(super) async fn enrolment_expires_exactly_at_300_seconds(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    seed_accounts(
        &db,
        &[
            AccountId::new(399),
            AccountId::new(400),
            AccountId::new(401),
        ],
    )
    .await;
    assert_eq!(TOTP_ENROLLMENT_TTL, Duration::from_mins(5));
    for (after, expected) in [
        (299, SecondFactorOutcome::Accepted),
        (300, SecondFactorOutcome::Rejected),
        (301, SecondFactorOutcome::Rejected),
    ] {
        let account = AccountId::new(100 + after);
        clock.set(T0);
        let enrollment = stage(&db, &store, account).await;
        assert_eq!(
            enrollment.expires_at().timestamp(),
            T0 + 300,
            "expires 300 s after staging"
        );
        clock.set(T0 + after);
        let code = code_at(enrollment.secret_base32(), clock.now());
        assert_eq!(
            confirm(&db, &store, account, &budget, &code).await,
            expected,
            "{after} s after staging"
        );
    }
    // Nothing staged, nothing enrolled.
    assert_eq!(
        confirm(&db, &store, BOB, &budget, &wrong_code(FIXED, T0)).await,
        SecondFactorOutcome::Rejected
    );
    assert_eq!(
        verify(&db, &store, BOB, &budget, &raw_code_at(FIXED, T0)).await,
        SecondFactorOutcome::Rejected
    );
    // Staged but not confirmed: login has no active secret.
    let enrollment = stage(&db, &store, BOB).await;
    let code = code_at(enrollment.secret_base32(), T0);
    assert_eq!(
        verify(&db, &store, BOB, &budget, &code).await,
        SecondFactorOutcome::Rejected
    );
    let wrong = wrong_code(&secret_bytes(enrollment.secret_base32()), T0);
    assert_eq!(
        confirm(&db, &store, BOB, &budget, &wrong).await,
        SecondFactorOutcome::Rejected
    );
    let status = store.status(BOB).await.expect("status");
    assert_eq!(status.totp_enabled_at, None);
    assert!(status.totp_enrollment_staged);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Re-enrolling keeps the active secret until the new one is confirmed, then replaces it.
pub(super) async fn re_enrolment_replaces_the_secret_only_when_confirmed(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    // The old secret is the fixed one, so its codes are known.
    adopt_fixed(&db, &store, ALICE).await;
    clock.set(T0 + 2 * STEP);
    let new = stage(&db, &store, ALICE).await;
    let new_key = secret_bytes(new.secret_base32());
    assert_eq!(
        verify(
            &db,
            &store,
            ALICE,
            &budget,
            &raw_code_at(FIXED, clock.now())
        )
        .await,
        SecondFactorOutcome::Accepted,
        "the old secret works while the new one is staged"
    );
    clock.set(T0 + 4 * STEP);
    assert_eq!(
        confirm(
            &db,
            &store,
            ALICE,
            &budget,
            &raw_code_at(&new_key, clock.now())
        )
        .await,
        SecondFactorOutcome::Accepted
    );
    // The first later step where the old code is none of the new secret's window codes, so the
    // rejection below is the old secret being gone, never a coincidence.
    // Each step collides with probability about 3/10^6, so a handful of steps is plenty.
    let later = (6..16)
        .map(|steps| T0 + steps * STEP)
        .find(|unix| {
            !(-1..=1).any(|offset| {
                raw_code_at(&new_key, unix + offset * STEP) == raw_code_at(FIXED, *unix)
            })
        })
        .expect("a step without a collision");
    clock.set(later);
    assert_eq!(
        verify(&db, &store, ALICE, &budget, &raw_code_at(FIXED, later)).await,
        SecondFactorOutcome::Rejected,
        "the old secret is gone"
    );
    assert_eq!(
        verify(&db, &store, ALICE, &budget, &raw_code_at(&new_key, later)).await,
        SecondFactorOutcome::Accepted
    );
    let status = store.status(ALICE).await.expect("status");
    assert_eq!(
        status.totp_enabled_at.map(|at| at.timestamp()),
        Some(T0 + 4 * STEP)
    );
    assert!(!status.totp_enrollment_staged);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The confirming request replaces the recovery codes in its own transaction, on the lock the
/// confirmation hands back (as Drive enrols): staying at the MFA stage is allowed.
pub(super) async fn a_confirmation_and_new_recovery_codes_share_a_transaction(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    let staged = stage(&db, &store, ALICE).await;
    let key = secret_bytes(staged.secret_base32());
    clock.set(T0 + STEP);
    let code = raw_code_at(&key, clock.now());
    let codes = enrol!(store, &db, ALICE, |held| async {
        let (held, outcome) = store.confirm_totp_in(held, &budget, &code).await?;
        assert_eq!(outcome, SecondFactorOutcome::Accepted);
        store
            .replace_recovery_codes_in(held, RecoveryCodeCount::new::<3>())
            .await
    })
    .expect("one transaction");
    assert_eq!(codes.codes().len(), 3);
    let status = store.status(ALICE).await.expect("status");
    assert_eq!(
        status.totp_enabled_at.map(|at| at.timestamp()),
        Some(T0 + STEP)
    );
    assert_eq!(status.recovery_codes_remaining, 3);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An envelope copied to another account, or from the pending slot to the active one, does not
/// open: `SecretUnreadable`, never `Accepted`.
pub(super) async fn secrets_are_bound_to_their_account_and_slot(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    let secret = enrol(&db, &store, ALICE, &clock).await;
    enrol(&db, &store, BOB, &clock).await;
    let alice = envelope_of(&db, ALICE).await;
    let backend = db.get_database_backend();
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "UPDATE {TOTP_TABLE} SET secret_envelope = {} WHERE account_id = {BOB}",
            placeholder(backend, 1)
        ),
        [alice.clone().into()],
    ))
    .await
    .expect("copy alice's envelope to bob");
    clock.set(T0 + 2 * STEP);
    let error = check(
        &db,
        &store,
        BOB,
        &budget,
        SecondFactorInput::Totp(&code_at(&secret, clock.now())),
    )
    .await
    .expect_err("another account's envelope");
    assert!(
        matches!(error, MfaStoreError::SecretUnreadable(Some(_))),
        "{error:?}"
    );

    // A staged (pending) envelope moved into the active slot.
    let pending = stage(&db, &store, ALICE).await;
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "UPDATE {TOTP_TABLE} SET secret_envelope = pending_envelope WHERE account_id = {ALICE}"
        ),
        [],
    ))
    .await
    .expect("move the pending envelope");
    let error = check(
        &db,
        &store,
        ALICE,
        &budget,
        SecondFactorInput::Totp(&code_at(pending.secret_base32(), clock.now())),
    )
    .await
    .expect_err("pending envelope in the active slot");
    assert!(
        matches!(error, MfaStoreError::SecretUnreadable(Some(_))),
        "{error:?}"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A store with a new key and the previous one opens old secrets and seals them again with the
/// new key when it accepts a code; afterwards the new key alone opens them.
pub(super) async fn key_rotation_reseals_on_acceptance(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let ready = migrate_mfa(&db, clock.clone()).await.expect("migrate");
    seed_accounts(&db, &ACCOUNTS).await;
    let sessions = super::pending::sessions_on(&ready, clock.clone()).await;
    let flows = super::flows_on(
        &db,
        clock.clone(),
        MfaSecretKeys::new(MasterKey::generate()),
    )
    .await;
    let with_keys = |keys: MfaSecretKeys| Stores {
        mfa: MfaStore::connect(&ready, keys.clone()).expect("store"),
        flows: flows.clone(),
        accounts: AccountStore::connect(&ready, ()).expect("account store"),
        import: TotpImport::new(keys, aster_forge_db::clock::Clock::new(clock.clone())),
        sessions: sessions.clone(),
    };
    let (old_key, new_key) = (MasterKey::generate(), MasterKey::generate());
    let old = with_keys(MfaSecretKeys::new(old_key.clone()));
    let budget = ample().await;
    let secret = enrol(&db, &old, ALICE, &clock).await;
    let sealed_with_old = envelope_of(&db, ALICE).await;

    let new_only = with_keys(MfaSecretKeys::new(new_key.clone()));
    clock.set(T0 + 2 * STEP);
    let error = check(
        &db,
        &new_only,
        ALICE,
        &budget,
        SecondFactorInput::Totp(&code_at(&secret, clock.now())),
    )
    .await
    .expect_err("the new key alone cannot open it yet");
    assert!(
        matches!(error, MfaStoreError::SecretUnreadable(Some(_))),
        "{error:?}"
    );

    let rotating = with_keys(MfaSecretKeys::new(new_key).with_previous(old_key));
    assert_eq!(
        verify(
            &db,
            &rotating,
            ALICE,
            &budget,
            &code_at(&secret, clock.now())
        )
        .await,
        SecondFactorOutcome::Accepted
    );
    assert_ne!(
        envelope_of(&db, ALICE).await,
        sealed_with_old,
        "sealed again"
    );
    clock.set(T0 + 4 * STEP);
    assert_eq!(
        verify(
            &db,
            &new_only,
            ALICE,
            &budget,
            &code_at(&secret, clock.now())
        )
        .await,
        SecondFactorOutcome::Accepted
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Concurrent verifications of one code, each in its own transaction on its own connection:
/// exactly one is accepted.
pub(super) async fn concurrent_verifications_of_one_code_have_one_winner(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    adopt_fixed(&db, &store, ALICE).await;
    clock.set(T0 + 2 * STEP);
    exactly_one_winner(
        &database,
        &db,
        &store,
        &raw_code_at(FIXED, T0 + 2 * STEP),
        |code| SecondFactorInput::Totp(code),
    )
    .await;
    db.close().await.expect("close");
    database.cleanup().await;
}
