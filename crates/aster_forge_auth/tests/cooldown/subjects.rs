//! Purposes, subjects, addresses, account holds and all-or-nothing starts.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;
use aster_forge_utils::time::TimestampProblem;

/// A cooldown is per purpose and subject: another purpose, another address, an account or a
/// flow are not cooling down.
pub(super) async fn purposes_and_subjects_are_independent(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let bob = address("bob@example.com");
    let alice_account = account_subject(&db, ALICE).await;
    let bob_account = account_subject(&db, BOB).await;
    let flow = flow(1);
    let alice_address = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(&db, &store, &RESET, &alice_address, period(60)).await,
        AllowanceDecision::Taken
    );
    assert_eq!(
        start(&db, &store, &EMAIL_CHANGE, &alice_address, period(60)).await,
        AllowanceDecision::Taken,
        "another purpose"
    );
    for subject in [
        CooldownSubject::Address(&bob),
        CooldownSubject::Subject(&flow),
    ] {
        assert_eq!(
            start(&db, &store, &RESET, &[subject], period(60)).await,
            AllowanceDecision::Taken,
            "{subject:?}"
        );
    }
    for (account, subject) in [(ALICE, &alice_account), (BOB, &bob_account)] {
        assert_eq!(
            start_holding(
                &db,
                &store,
                Some(account),
                &RESET,
                &[CooldownSubject::Subject(subject)],
                period(60)
            )
            .await
            .expect("start"),
            AllowanceDecision::Taken
        );
    }
    assert_eq!(
        start(&db, &store, &RESET, &alice_address, period(60)).await,
        cooling(60),
        "the first one still runs"
    );
    assert_eq!(row_count(&db).await, 6);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An address cools down in an anonymous transaction, every spelling of it alike, and the table
/// holds only its keyed digest: no address bytes, and not its plain SHA-256.
pub(super) async fn addresses_cool_down_without_an_account_and_are_never_stored(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let spelled = address("  Alice@Example.COM");
    let canonical = address("alice@example.com");
    assert_eq!(
        start(
            &db,
            &store,
            &RESET,
            &[CooldownSubject::Address(&spelled)],
            period(60)
        )
        .await,
        AllowanceDecision::Taken
    );
    assert_eq!(
        start(
            &db,
            &store,
            &RESET,
            &[CooldownSubject::Address(&canonical)],
            period(60)
        )
        .await,
        cooling(60),
        "one address, one cooldown"
    );
    let stored = stored_text(&db).await;
    let digest = &stored[1];
    assert_eq!(digest.len(), 64);
    assert!(
        digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    let unkeyed = |text: &str| aster_forge_crypto::sha256_hex(text.as_bytes());
    for text in &stored {
        for leaked in ["alice", "example", "@"] {
            assert!(!text.contains(leaked), "{leaked} in {text}");
        }
        assert_ne!(text, &unkeyed("address:alice@example.com"));
        assert_ne!(text, &unkeyed("alice@example.com"));
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An account subject starts only in a transaction holding that account: another account or
/// none is `AccountNotHeld`, and nothing is written.
pub(super) async fn account_subjects_need_their_account_held(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = account_subject(&db, ALICE).await;
    let other = address("other@example.com");
    for holder in [Some(BOB), None] {
        let refused = start_holding(
            &db,
            &store,
            holder,
            &RESET,
            &[
                CooldownSubject::Address(&other),
                CooldownSubject::Subject(&alice),
            ],
            period(60),
        )
        .await;
        assert!(
            matches!(refused, Err(CooldownStoreError::AccountNotHeld)),
            "{holder:?}: {refused:?}"
        );
    }
    assert_eq!(row_count(&db).await, 0, "nothing was written");
    assert_eq!(
        start_holding(
            &db,
            &store,
            Some(ALICE),
            &RESET,
            &[CooldownSubject::Subject(&alice)],
            period(60)
        )
        .await
        .expect("start"),
        AllowanceDecision::Taken
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Several subjects start together or not at all: one cooling subject refuses the start with
/// the longest wait, and the others stay free. A subject listed twice counts once; no subjects
/// is refused.
pub(super) async fn several_subjects_start_all_or_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let a = address("a@example.com");
    let b = address("b@example.com");
    let c = address("c@example.com");
    let flow = flow(1);
    let a_and_flow = [
        CooldownSubject::Address(&a),
        CooldownSubject::Subject(&flow),
    ];
    assert_eq!(
        start(&db, &store, &RESET, &a_and_flow, period(60)).await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 20);
    assert_eq!(
        start(
            &db,
            &store,
            &RESET,
            &[CooldownSubject::Address(&b)],
            period(60)
        )
        .await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 30);
    assert_eq!(
        start(
            &db,
            &store,
            &RESET,
            &[
                CooldownSubject::Address(&c),
                CooldownSubject::Address(&a),
                CooldownSubject::Address(&b)
            ],
            period(60)
        )
        .await,
        cooling(50),
        "the longest wait: b ends at t0 + 80"
    );
    // The refusal started nothing: c is free; its row is a placeholder whose cooldown ended at
    // the epoch.
    assert_eq!(row_count(&db).await, 4);
    assert_eq!(
        store
            .delete_expired(NonZeroU32::new(10).expect("limit"))
            .await
            .expect("delete"),
        1,
        "only the placeholder ended"
    );
    assert_eq!(
        start(
            &db,
            &store,
            &RESET,
            &[CooldownSubject::Address(&c)],
            period(60)
        )
        .await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 60);
    let twice = [CooldownSubject::Address(&a), CooldownSubject::Address(&a)];
    assert_eq!(
        start(&db, &store, &RESET, &twice, period(60)).await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 61);
    assert_eq!(
        start(&db, &store, &RESET, &a_and_flow, period(60)).await,
        cooling(59),
        "a restarted at t0 + 60; the flow had ended"
    );
    let empty = start_holding(&db, &store, None, &RESET, &[], period(60)).await;
    assert!(
        matches!(
            empty,
            Err(CooldownStoreError::InvalidEntry {
                field: CooldownField::Subjects,
                problem: VerificationFieldProblem::Empty
            })
        ),
        "{empty:?}"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A clock before the epoch, or one whose cooldown would end after 9999-12-31, is `Clock`, and
/// nothing is started; a cooldown ending exactly at the last storable second starts.
pub(super) async fn the_clock_stays_within_what_backends_store(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(-1);
    let store = ready_store(&db, clock.clone()).await;
    let a = address("a@example.com");
    let b = address("b@example.com");
    let refused = start_holding(
        &db,
        &store,
        None,
        &RESET,
        &[CooldownSubject::Address(&a)],
        period(60),
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(CooldownStoreError::Clock(TimestampProblem::BeforeUnixEpoch))
        ),
        "{refused:?}"
    );
    clock.set(STORED_MAX - 60);
    assert_eq!(
        start(
            &db,
            &store,
            &RESET,
            &[CooldownSubject::Address(&a)],
            period(60)
        )
        .await,
        AllowanceDecision::Taken
    );
    clock.set(STORED_MAX - 59);
    let refused = start_holding(
        &db,
        &store,
        None,
        &RESET,
        &[CooldownSubject::Address(&b)],
        period(60),
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(CooldownStoreError::Clock(TimestampProblem::AfterYear9999))
        ),
        "{refused:?}"
    );
    assert_eq!(row_count(&db).await, 1, "the refusals rolled back");
    db.close().await.expect("close");
    database.cleanup().await;
}
