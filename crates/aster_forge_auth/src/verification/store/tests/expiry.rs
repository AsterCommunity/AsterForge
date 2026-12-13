//! Account subjects, exact expiry, the lifetime cap and attempt counting.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// An account subject needs the transaction to hold that account: another account or none is
/// refused before anything is written. Flow subjects work without an account. Codes are an
/// account's only: their entries take an `AccountHeld` transaction, and another account's is
/// refused too.
pub(super) async fn account_subjects_need_their_account_held(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = account_subject(&db, ALICE).await;
    let error = as_account!(&db, BOB, |_bob, token| mail_link(
        &store,
        token,
        &RESET,
        &alice,
        None,
        ttl(600)
    ))
    .expect_err("Bob's transaction");
    assert!(
        matches!(error, VerificationStoreError::AccountNotHeld),
        "{error:?}"
    );
    #[cfg(feature = "mfa")]
    {
        let error = as_account!(&db, BOB, |_bob, token| store.reissue_code_in(
            token,
            &EMAIL_CODE,
            &alice,
            &code_target(),
            policy(5)
        ))
        .expect_err("Bob's transaction issues Alice's code");
        assert!(
            matches!(error, VerificationStoreError::AccountNotHeld),
            "{error:?}"
        );
        let code = issue_code(&db, &store, ALICE, 5).await;
        let error = as_account!(&db, BOB, |_bob, token| store.consume_account_code_in(
            token,
            &EMAIL_CODE,
            &alice,
            code.code()
        ))
        .expect_err("Bob's transaction checks Alice's code");
        assert!(
            matches!(error, VerificationStoreError::AccountNotHeld),
            "{error:?}"
        );
        assert_eq!(
            attempts_left(&store, &alice).await,
            Some(5),
            "the refused check spent nothing"
        );
        as_account!(&db, ALICE, |subject, token| store.revoke_in(
            token,
            &EMAIL_CODE,
            &subject
        ))
        .expect("revoke");
    }
    assert_eq!(row_count(&db).await, 0, "nothing written");

    let link = issue_link(&db, &store, ALICE, &RESET, None).await;
    let found = store
        .find_link(&RESET, link.secret())
        .await
        .expect("find")
        .expect("live");
    let error =
        anonymous!(&db, |token| store.consume_link_in(&token, found)).expect_err("no account");
    assert!(matches!(error, VerificationStoreError::AccountNotHeld));
    assert!(matches!(
        anonymous!(&db, |token| store.revoke_in(&token, &RESET, &alice)),
        Err(VerificationStoreError::AccountNotHeld)
    ));
    assert!(
        confirm_link(&db, &store, &RESET, link.secret().expose())
            .await
            .is_some(),
        "the refusals left the link live"
    );

    db.close().await.expect("close");
    database.cleanup().await;
}

/// `expires_at - 1` is live and `expires_at` is dead, for links and codes.
pub(super) async fn tokens_expire_exactly_at_expires_at(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let link = issue_link(&db, &store, ALICE, &RESET, None).await;
    clock.set(T0 + 599);
    let found = store
        .find_link(&RESET, link.secret())
        .await
        .expect("find")
        .expect("live at expires_at - 1");
    clock.set(T0 + 600);
    assert!(
        store
            .find_link(&RESET, link.secret())
            .await
            .expect("find")
            .is_none(),
        "dead at expires_at"
    );
    let late = as_account!(&db, ALICE, |_subject, token| store
        .consume_link_in(token, found))
    .expect("consume");
    assert!(late.is_none(), "found in time, consumed too late");
    clock.set(T0);
    let link = issue_link(&db, &store, ALICE, &RESET, None).await;
    clock.set(T0 + 599);
    assert!(
        confirm_link(&db, &store, &RESET, link.secret().expose())
            .await
            .is_some()
    );

    #[cfg(feature = "mfa")]
    {
        clock.set(T0);
        let code = issue_code(&db, &store, ALICE, 5).await;
        clock.set(T0 + 600);
        assert_eq!(
            consume_code(&db, &store, ALICE, code.code()).await,
            CodeVerdict::Rejected
        );
        clock.set(T0);
        let code = issue_code(&db, &store, ALICE, 5).await;
        clock.set(T0 + 599);
        assert!(matches!(
            consume_code(&db, &store, ALICE, code.code()).await,
            CodeVerdict::Accepted(_)
        ));
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Readings carry microseconds (#219): a token issued at `t0 + 0.25 s` expires exactly 600 s
/// later, live one microsecond before and dead at it. The clock stepping back an hour after the
/// issue only keeps it live longer (until the clock reaches `expires_at` again), never panics.
pub(super) async fn tokens_expire_at_the_microsecond_and_survive_a_backward_step(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    clock.advance_micros(250_000);
    let link = issue_link(&db, &store, ALICE, &RESET, None).await;
    let expires_at = at(T0 + 600) + chrono::TimeDelta::microseconds(250_000);
    assert_eq!(link.expires_at(), expires_at);
    clock.advance(-3_600);
    assert!(
        store
            .find_link(&RESET, link.secret())
            .await
            .expect("find")
            .is_some(),
        "an hour behind: still live"
    );
    clock.set(T0 + 600);
    clock.advance_micros(249_999);
    assert!(
        store
            .find_link(&RESET, link.secret())
            .await
            .expect("find")
            .is_some(),
        "one microsecond before expires_at"
    );
    clock.advance_micros(1);
    assert!(
        store
            .find_link(&RESET, link.secret())
            .await
            .expect("find")
            .is_none(),
        "dead exactly at expires_at"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A lifetime cap ends a token early; a cap not after the store's time is refused, and the
/// callback's error rolls the issue back.
pub(super) async fn the_lifetime_cap_bounds_the_expiry(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let capped = as_account!(&db, ALICE, |subject, token| mail_link(
        &store,
        token,
        &RESET,
        &subject,
        None,
        ttl(600).not_after(at(T0 + 100))
    ))
    .expect("issue");
    assert_eq!(capped.expires_at(), at(T0 + 100));
    clock.set(T0 + 100);
    assert!(
        confirm_link(&db, &store, &RESET, capped.secret().expose())
            .await
            .is_none()
    );
    #[cfg(feature = "mfa")]
    {
        let code = as_account!(&db, ALICE, |subject, token| store.reissue_code_in(
            token,
            &EMAIL_CODE,
            &subject,
            &code_target(),
            CodePolicy::new(
                CodeDigits::new::<6>(),
                CodeAttempts::new::<5>(),
                ttl(600).not_after(at(T0 + 150)),
            )
        ))
        .expect("issue")
        .expect("attempts left");
        assert_eq!(code.expires_at(), at(T0 + 150));
    }

    let rows = row_count(&db).await;
    let error = as_account!(&db, BOB, |subject, token| mail_link(
        &store,
        token,
        &RESET,
        &subject,
        None,
        ttl(600).not_after(at(T0 + 100))
    ))
    .expect_err("the cap passed");
    assert!(matches!(
        error,
        VerificationStoreError::InvalidEntry {
            field: VerificationField::NotAfter,
            problem: VerificationFieldProblem::NotInTheFuture
        }
    ));
    assert_eq!(
        row_count(&db).await,
        rows,
        "the refused issue rolled back, placeholder row included"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `max - 1` misses then the right code is accepted; `max` misses exhaust it; a malformed code
/// spends one attempt; a rolled-back miss spends nothing.
#[cfg(feature = "mfa")]
pub(super) async fn codes_count_attempts(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = account_subject(&db, ALICE).await;

    let code = issue_code(&db, &store, ALICE, 3).await;
    for left in [2, 1] {
        assert_eq!(
            consume_code(&db, &store, ALICE, &wrong(code.code())).await,
            CodeVerdict::Rejected
        );
        assert_eq!(attempts_left(&store, &alice).await, Some(left));
    }
    assert!(matches!(
        consume_code(&db, &store, ALICE, code.code()).await,
        CodeVerdict::Accepted(_)
    ));

    let code = issue_code(&db, &store, ALICE, 3).await;
    for _ in 0..3 {
        assert_eq!(
            consume_code(&db, &store, ALICE, &wrong(code.code())).await,
            CodeVerdict::Rejected
        );
    }
    assert_eq!(attempts_left(&store, &alice).await, None, "exhausted");
    assert_eq!(
        consume_code(&db, &store, ALICE, code.code()).await,
        CodeVerdict::Rejected,
        "the right code after max misses"
    );

    let code = issue_code(&db, &store, ALICE, 2).await;
    for malformed in ["12345", "abcdef"] {
        assert_eq!(
            consume_code(&db, &store, ALICE, malformed).await,
            CodeVerdict::Rejected
        );
    }
    assert_eq!(
        consume_code(&db, &store, ALICE, code.code()).await,
        CodeVerdict::Rejected,
        "two malformed inputs spent both attempts"
    );

    let code = issue_code(&db, &store, ALICE, 1).await;
    let accounts = accounts_of(&db).await;
    let rolled_back = with_transaction(&AuthConnection::new(&db), async |auth| {
        let held = hold(&accounts, auth, ALICE).await;
        let subject = VerificationSubject::account_of(held.auth())?;
        let held = held.advance::<Token>();
        let token = held.auth();
        let verdict = store
            .consume_account_code_in(token, &EMAIL_CODE, &subject, &wrong(code.code()))
            .await?;
        assert_eq!(verdict, CodeVerdict::Rejected);
        Err::<(), _>(VerificationStoreError::Clock(
            aster_forge_utils::time::TimestampProblem::AfterYear9999,
        ))
    })
    .await;
    assert!(rolled_back.is_err());
    assert_eq!(
        attempts_left(&store, &alice).await,
        Some(1),
        "the rollback restored it"
    );
    assert!(matches!(
        consume_code(&db, &store, ALICE, code.code()).await,
        CodeVerdict::Accepted(_)
    ));
    db.close().await.expect("close");
    database.cleanup().await;
}
