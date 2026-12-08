//! The test-support read `find` (feature `test-support`): when a purpose and subject's cooldown
//! ends, as a start stamped it.

use super::*;

/// `find` returns `None` before any start, then the end a start stamped from the clock reading
/// after its locks (the reading plus the period), for every subject of that start (account and
/// address alike). A refused start leaves it unchanged and the placeholder it leaves for another
/// subject reads `None`, a later start moves it, the end stays readable after it passed, and
/// another purpose or subject is its own row.
pub(super) async fn find_reads_when_a_cooldown_ends(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = account_subject(&db, ALICE).await;
    let address = address("alice@example.com");
    let ends = async |purpose: &VerificationPurpose| {
        (
            store
                .find(purpose, CooldownSubject::Subject(&alice))
                .await
                .expect("find"),
            store
                .find(purpose, CooldownSubject::Address(&address))
                .await
                .expect("find"),
        )
    };
    assert_eq!(ends(&EMAIL_CHANGE).await, (None, None));

    clock.set(T0 + 5);
    assert_eq!(
        start_holding(
            &db,
            &store,
            Some(ALICE),
            &EMAIL_CHANGE,
            &[
                CooldownSubject::Subject(&alice),
                CooldownSubject::Address(&address)
            ],
            period(60),
        )
        .await
        .expect("start"),
        CooldownDecision::Started
    );
    assert_eq!(
        ends(&EMAIL_CHANGE).await,
        (Some(at(T0 + 65)), Some(at(T0 + 65)))
    );

    // Refused while cooling down: nothing moves.
    clock.set(T0 + 30);
    assert_eq!(
        start(
            &db,
            &store,
            &EMAIL_CHANGE,
            &[CooldownSubject::Address(&address)],
            period(60)
        )
        .await,
        cooling(35)
    );
    assert_eq!(
        ends(&EMAIL_CHANGE).await,
        (Some(at(T0 + 65)), Some(at(T0 + 65)))
    );

    // After the end, a start of the address alone moves its end only; the account's stays.
    clock.set(T0 + 100);
    assert_eq!(
        start(
            &db,
            &store,
            &EMAIL_CHANGE,
            &[CooldownSubject::Address(&address)],
            period(60)
        )
        .await,
        CooldownDecision::Started
    );
    assert_eq!(
        ends(&EMAIL_CHANGE).await,
        (Some(at(T0 + 65)), Some(at(T0 + 160)))
    );

    a_refused_starts_placeholder_reads_none(&db, &store, &clock, &address).await;

    // Another purpose and another address are their own rows.
    assert_eq!(ends(&RESET).await, (None, None));
    assert_eq!(
        store
            .find(
                &EMAIL_CHANGE,
                CooldownSubject::Address(&super::address("bob@example.com"))
            )
            .await
            .expect("find"),
        None
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A start refused because `cooling_address` is still cooling down (until `T0 + 160`) leaves a
/// placeholder for its other subject, which never started: `find` reads `None` for it.
async fn a_refused_starts_placeholder_reads_none(
    db: &DatabaseConnection,
    store: &CooldownStore,
    clock: &ManualClock,
    cooling_address: &NormalizedEmail,
) {
    let other = super::address("other@example.com");
    clock.set(T0 + 110);
    assert_eq!(
        start(
            db,
            store,
            &EMAIL_CHANGE,
            &[
                CooldownSubject::Address(&other),
                CooldownSubject::Address(cooling_address)
            ],
            period(60)
        )
        .await,
        cooling(50)
    );
    assert_eq!(
        store
            .find(&EMAIL_CHANGE, CooldownSubject::Address(&other))
            .await
            .expect("find"),
        None,
        "a placeholder is not a cooldown"
    );
}
