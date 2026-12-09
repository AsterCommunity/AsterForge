//! The test-support read `list` (feature `test-support`): every stored token of a purpose, live
//! or not, with its times and state.

use aster_forge_auth::verification::VerificationTokenSnapshot;

use super::*;

/// `list` returns no token before an issue; one per subject after issues and supersedes (a
/// re-issue replaces the subject's row); the consumed one with its `consumed_at` and not live;
/// every one not live once the clock passes their expiry; and nothing of another purpose.
pub(super) async fn list_reads_every_token_of_a_purpose(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    assert_eq!(store.list(&EMAIL_CHANGE).await.expect("list"), []);

    let first = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, None).await;
    clock.set(T0 + 10);
    issue_link(&db, &store, BOB, &EMAIL_CHANGE, None).await;
    // Alice's link is issued again later, for another address (a live link of the same target
    // would be mailed again): it supersedes the first in place.
    clock.set(T0 + 20);
    let other = VerificationTarget::new("new@example.com").expect("target");
    let again = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, Some(&other)).await;
    issue_link(&db, &store, ALICE, &RESET, None).await;

    let alice = account_subject(&db, ALICE).await;
    let bob = account_subject(&db, BOB).await;
    let link = |subject: &VerificationSubject, issued: i64| VerificationTokenSnapshot {
        subject: subject.clone(),
        kind: VerificationKind::Link,
        issued_at: at(issued),
        expires_at: at(issued + 600),
        consumed_at: None,
        attempts_left: 1,
        live: true,
    };
    let mut expected = vec![link(&alice, T0 + 20), link(&bob, T0 + 10)];
    expected.sort_by(|left, right| left.subject.as_str().cmp(right.subject.as_str()));
    assert_eq!(store.list(&EMAIL_CHANGE).await.expect("list"), expected);
    assert_eq!(
        store
            .list(&EMAIL_CHANGE)
            .await
            .expect("list")
            .iter()
            .filter(|token| token.live)
            .count(),
        2,
        "one live token per subject after the supersede"
    );
    assert!(
        confirm_link(&db, &store, &EMAIL_CHANGE, first.secret().expose())
            .await
            .is_none(),
        "the superseded link no longer verifies"
    );

    // Alice's link is consumed: kept, not live, with the time it was consumed.
    clock.set(T0 + 30);
    confirm_link(&db, &store, &EMAIL_CHANGE, again.secret().expose())
        .await
        .expect("consume");
    let listed = store.list(&EMAIL_CHANGE).await.expect("list");
    let alice_token = listed
        .iter()
        .find(|token| token.subject == alice)
        .expect("alice's token");
    assert_eq!(alice_token.consumed_at, Some(at(T0 + 30)));
    assert_eq!(alice_token.attempts_left, 0);
    assert!(!alice_token.live);
    let bob_token = listed
        .iter()
        .find(|token| token.subject == bob)
        .expect("bob's token");
    assert!(bob_token.live);

    // At Bob's expiry exactly, it no longer verifies; its row stays.
    clock.set(T0 + 610);
    let listed = store.list(&EMAIL_CHANGE).await.expect("list");
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|token| !token.live));
    clock.set(T0 + 609);
    assert!(
        store
            .list(&EMAIL_CHANGE)
            .await
            .expect("list")
            .iter()
            .any(|token| token.subject == bob && token.live),
        "a second before its expiry it still verifies"
    );

    // The reset purpose holds Alice's other link only.
    assert_eq!(
        store
            .list(&RESET)
            .await
            .expect("list")
            .iter()
            .map(|token| token.subject.clone())
            .collect::<Vec<_>>(),
        [alice]
    );
    assert_eq!(store.list(&EMAIL_CODE).await.expect("list"), []);
    db.close().await.expect("close");
    database.cleanup().await;
}
