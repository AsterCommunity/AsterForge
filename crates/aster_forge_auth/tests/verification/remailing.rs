//! Mailing a live link again: the same link while more than half its lifetime is left and its
//! target, binding and key are unchanged; a new link otherwise, never a dead one.

use super::*;

/// A link with more than half its lifetime left is mailed again: the same secret, issue and
/// expiry (a repeat never extends it), still verifying. At exactly half a new link supersedes it.
pub(super) async fn a_live_link_is_mailed_again_until_half_its_lifetime(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let first = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert!(!first.is_repeat(), "the first mail is a new link");

    // 301 of 600 seconds left.
    clock.set(T0 + 299);
    let again = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert!(again.is_repeat(), "more than half left: mailed again");
    assert_eq!(again.issue_id(), first.issue_id(), "the same issue");
    assert_eq!(
        again.secret().expose(),
        first.secret().expose(),
        "the same link"
    );
    assert_eq!(
        again.expires_at(),
        at(T0 + 600),
        "a repeat keeps the expiry"
    );
    let pending = store
        .find_pending(&RESET, &account_subject(&db, ALICE).await)
        .await
        .expect("pending")
        .expect("live");
    assert_eq!(
        (pending.issued_at(), pending.expires_at()),
        (at(T0), at(T0 + 600)),
        "the stored issue is untouched"
    );
    assert_eq!(row_count(&db).await, 1);

    // 300 of 600 seconds left: no longer more than half.
    clock.set(T0 + 300);
    let new = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert!(!new.is_repeat(), "half left: a new link");
    assert_ne!(new.issue_id(), first.issue_id());
    assert_eq!(new.expires_at(), at(T0 + 900));
    assert!(
        store
            .find_link(&RESET, first.secret())
            .await
            .expect("find")
            .is_none(),
        "the new link superseded the one mailed twice"
    );
    assert!(
        confirm_link(&db, &store, &RESET, new.secret().expose())
            .await
            .is_some()
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A change of the target, or of its binding alone, always issues a new link, even with the
/// whole lifetime left: a link mailed again carries what it was issued with.
pub(super) async fn a_changed_target_issues_a_new_link(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let target = |value: &str, binding: &str| {
        VerificationTarget::new(value)
            .and_then(|target| target.with_binding(binding))
            .expect("target")
    };
    let first = target("new@example.com", "old@example.com");
    let other_value = target("newer@example.com", "old@example.com");
    let other_binding = target("new@example.com", "older@example.com");
    let unbound = VerificationTarget::new("new@example.com").expect("target");

    let mut previous = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, Some(&first)).await;
    let same = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, Some(&first)).await;
    assert!(same.is_repeat(), "the same target is mailed again");
    for (target, why) in [
        (Some(&other_value), "another target"),
        (Some(&other_binding), "another binding"),
        (Some(&unbound), "no binding"),
        (None, "no target"),
    ] {
        let mailed = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, target).await;
        assert!(!mailed.is_repeat(), "{why}: a new link");
        assert_ne!(mailed.issue_id(), previous.issue_id(), "{why}");
        let record = confirm_link(&db, &store, &EMAIL_CHANGE, mailed.secret().expose())
            .await
            .expect("the new link works");
        assert_eq!(record.target(), target, "{why}: it carries the new target");
        // That link is consumed; the next round compares against a live link of `first` again.
        previous = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, Some(&first)).await;
        assert!(
            !previous.is_repeat(),
            "a consumed link is never mailed again"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// After a link key change the live link still verifies (its hash is stored), but it is not
/// mailed again: the new key does not derive it, so a new link is issued.
pub(super) async fn a_key_change_issues_a_new_link(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let first = issue_link(&db, &store, ALICE, &RESET, None).await;

    let ready = migrate(&db, clock.clone()).await.expect("migrate");
    let rotated = VerificationTokenStore::connect_with(
        &ready,
        TokenKeys::new(
            CodeHashKey::new(&KEY).expect("key"),
            LinkKey::new(&[0x25; 32]).expect("link key"),
        ),
    )
    .expect("store");
    assert!(
        rotated
            .find_link(&RESET, first.secret())
            .await
            .expect("find")
            .is_some(),
        "the outstanding link still verifies under the new key"
    );
    let mailed = issue_link(&db, &rotated, ALICE, &RESET, None).await;
    assert!(
        !mailed.is_repeat(),
        "the new key does not derive the live link"
    );
    assert_ne!(mailed.issue_id(), first.issue_id());
    assert_ne!(mailed.secret().expose(), first.secret().expose());
    assert!(
        confirm_link(&db, &rotated, &RESET, mailed.secret().expose())
            .await
            .is_some()
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A plan that read a live link which was replaced before the mail (another transaction issued a
/// new one meanwhile, same target: possible for a flow subject, whose plan holds no account)
/// issues a new link under the row's lock. Mailing "again" there would send the planned issue's
/// secret, which no longer verifies.
pub(super) async fn a_stale_plan_issues_a_new_link(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let flow = VerificationSubject::flow(&[9; 32]);
    let first = mail_flow(&db, &store, &flow).await;

    let plan =
        anonymous!(&db, |token| store.plan_link_in(&token, &RESET, &flow, None)).expect("plan");
    assert!(plan.is_repeat(), "the plan read the live link");
    // Half the lifetime has gone: the next mail replaces the planned issue, same target.
    clock.set(T0 + 300);
    let replaced = mail_flow(&db, &store, &flow).await;
    assert!(!replaced.is_repeat());

    let mailed = anonymous!(&db, |token| store.mail_link_in(&token, plan, ttl(600))).expect("mail");
    assert!(!mailed.is_repeat(), "the planned issue is gone: a new link");
    assert_ne!(mailed.issue_id(), first.issue_id());
    assert_ne!(mailed.issue_id(), replaced.issue_id());
    assert!(
        store
            .find_link(&RESET, mailed.secret())
            .await
            .expect("find")
            .is_some(),
        "and it verifies"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Mails a link for the flow `flow` in an anonymous transaction.
async fn mail_flow(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    flow: &VerificationSubject,
) -> IssuedLink {
    anonymous!(db, |token| mail_link(
        store,
        &token,
        &RESET,
        flow,
        None,
        ttl(600)
    ))
    .expect("mail")
}
