//! Mailing a live link again: the same link while more than half its lifetime is left and its
//! target, binding and key are unchanged; a new link otherwise, never a dead one. The mail judges
//! the row it locked, whatever the plan read.

use crate::verification::LinkPlan;

use super::*;

/// A link with more than half its lifetime left is mailed again: the same secret, issue and
/// expiry (a repeat never extends it), still verifying. At exactly half a new link supersedes it.
pub(super) async fn a_live_link_is_mailed_again_until_half_its_lifetime(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let first = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert_eq!(
        first.mailing(),
        Mailing::New,
        "the first mail is a new link"
    );

    // 301 of 600 seconds left.
    clock.set(T0 + 299);
    let again = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert_eq!(
        again.mailing(),
        Mailing::Again,
        "more than half left: mailed again"
    );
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
    let pending = live_row(&store, &RESET, &account_subject(&db, ALICE).await)
        .await
        .expect("live");
    assert_eq!(
        (pending.issued_at, pending.expires_at),
        (at(T0), at(T0 + 600)),
        "the stored issue is untouched"
    );
    assert_eq!(row_count(&db).await, 1);

    // 300 of 600 seconds left: no longer more than half.
    clock.set(T0 + 300);
    let new = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert_eq!(new.mailing(), Mailing::New, "half left: a new link");
    assert_ne!(new.secret().expose(), first.secret().expose());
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

/// A repeat's expiry only ever moves earlier: a request with an earlier cap or a shorter
/// lifetime binds the link already out (stored, under the lock), and a longer one leaves it.
pub(super) async fn a_repeat_only_ever_shortens_the_expiry(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let first = issue_link(&db, &store, ALICE, &RESET, None).await;
    let alice = account_subject(&db, ALICE).await;
    let mail = |lifetime: Lifetime| {
        let store = store.clone();
        let db = db.clone();
        async move {
            as_account!(&db, ALICE, |subject, token| mail_link(
                &store, token, &RESET, &subject, None, lifetime
            ))
            .expect("mail")
        }
    };
    let stored = async || {
        live_row(&store, &RESET, &alice)
            .await
            .expect("live")
            .expires_at
    };

    clock.set(T0 + 100);
    let capped = mail(ttl(600).not_after(at(T0 + 400))).await;
    assert_eq!(capped.mailing(), Mailing::Again);
    assert_eq!(capped.secret().expose(), first.secret().expose());
    assert_eq!(
        capped.expires_at(),
        at(T0 + 400),
        "an earlier cap binds the repeat"
    );
    assert_eq!(stored().await, at(T0 + 400), "and is stored");

    clock.set(T0 + 150);
    let longer = mail(ttl(600)).await;
    assert_eq!(longer.mailing(), Mailing::Again);
    assert_eq!(
        longer.expires_at(),
        at(T0 + 400),
        "a longer lifetime never extends it"
    );
    assert_eq!(stored().await, at(T0 + 400));

    clock.set(T0 + 160);
    let shorter = mail(ttl(100)).await;
    assert_eq!(shorter.mailing(), Mailing::Again);
    assert_eq!(
        shorter.expires_at(),
        at(T0 + 260),
        "a shorter lifetime binds it too"
    );
    assert_eq!(stored().await, at(T0 + 260));
    clock.set(T0 + 260);
    assert!(
        confirm_link(&db, &store, &RESET, first.secret().expose())
            .await
            .is_none(),
        "the link already out stops at the shortened expiry"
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
    assert_eq!(
        same.mailing(),
        Mailing::Again,
        "the same target is mailed again"
    );
    for (target, why) in [
        (Some(&other_value), "another target"),
        (Some(&other_binding), "another binding"),
        (Some(&unbound), "no binding"),
        (None, "no target"),
    ] {
        let mailed = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, target).await;
        assert_eq!(mailed.mailing(), Mailing::New, "{why}: a new link");
        assert_ne!(
            mailed.secret().expose(),
            previous.secret().expose(),
            "{why}"
        );
        let record = confirm_link(&db, &store, &EMAIL_CHANGE, mailed.secret().expose())
            .await
            .expect("the new link works");
        assert_eq!(
            record.target.as_ref(),
            target,
            "{why}: it carries the new target"
        );
        // That link is consumed; the next round compares against a live link of `first` again.
        previous = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, Some(&first)).await;
        assert_eq!(
            previous.mailing(),
            Mailing::New,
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
    let rotated =
        VerificationTokenStore::connect(&ready, TokenKeys::derive(&master('r'))).expect("store");
    assert!(
        rotated
            .find_link(&RESET, first.secret())
            .await
            .expect("find")
            .is_some(),
        "the outstanding link still verifies under the new key"
    );
    let mailed = issue_link(&db, &rotated, ALICE, &RESET, None).await;
    assert_eq!(
        mailed.mailing(),
        Mailing::New,
        "the new key does not derive the live link"
    );
    assert_ne!(mailed.secret().expose(), first.secret().expose());
    assert!(
        rotated
            .find_link(&RESET, first.secret())
            .await
            .expect("find")
            .is_none(),
        "the new issue superseded the link of the old key"
    );
    assert!(
        confirm_link(&db, &rotated, &RESET, mailed.secret().expose())
            .await
            .is_some()
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A link that is dead when the mail locks its row is never mailed again: after a revocation,
/// and after its expiry, a request gets a new link.
pub(super) async fn a_dead_link_is_never_mailed_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let revoked = issue_link(&db, &store, ALICE, &RESET, None).await;
    as_account!(&db, ALICE, |subject, token| store
        .revoke_in(token, &RESET, &subject))
    .expect("revoke");
    let after_revoke = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert_eq!(after_revoke.mailing(), Mailing::New, "revoked: a new link");
    assert_ne!(after_revoke.secret().expose(), revoked.secret().expose());

    clock.set(T0 + 600);
    let after_expiry = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert_eq!(after_expiry.mailing(), Mailing::New, "expired: a new link");
    assert_ne!(
        after_expiry.secret().expose(),
        after_revoke.secret().expose()
    );
    assert!(
        confirm_link(&db, &store, &RESET, after_expiry.secret().expose())
            .await
            .is_some()
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The mail judges the row it locked, not the plan: a plan read before another request wrote the
/// row (possible for a flow subject, whose plan holds no account) mails the link that request
/// left, whichever way the plan went.
pub(super) async fn a_stale_plan_mails_the_link_on_the_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let flow = VerificationSubject::flow(&[9; 32]);
    let planned = mail_flow(&db, &store, &flow).await;

    // A plan of a repeat, mailed once the planned link has crossed half its lifetime: judged on
    // the locked row, a new link (the plan alone would mail a link with too little time left).
    let plan = plan_flow(&db, &store, &flow).await;
    assert_eq!(
        plan.mailing(),
        Mailing::Again,
        "the plan read the live link"
    );
    clock.set(T0 + 300);
    let mailed = anonymous!(&db, |token| store.mail_link_in(&token, plan, ttl(600))).expect("mail");
    assert_eq!(
        mailed.mailing(),
        Mailing::New,
        "planned repeat, half gone under the lock: a new link"
    );
    assert_ne!(mailed.secret().expose(), planned.secret().expose());

    // A plan of a new link, then another request issues one: that one is mailed again, so the
    // plan's request never ends the link the other just mailed.
    clock.set(T0 + 600);
    let plan = plan_flow(&db, &store, &flow).await;
    assert_eq!(
        plan.mailing(),
        Mailing::New,
        "half of the fresh link's lifetime has gone"
    );
    let other = mail_flow(&db, &store, &flow).await;
    assert_eq!(other.mailing(), Mailing::New);
    let mailed = anonymous!(&db, |token| store.mail_link_in(&token, plan, ttl(600))).expect("mail");
    assert_eq!(
        mailed.mailing(),
        Mailing::Again,
        "planned new: the other request's link again"
    );
    assert_eq!(mailed.secret().expose(), other.secret().expose());
    assert!(
        store
            .find_link(&RESET, other.secret())
            .await
            .expect("find")
            .is_some(),
        "the other request's link still verifies"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Two resends of a flow's link at once, after half its lifetime (`PostgreSQL` and `MySQL`): both
/// plan a new link and pause between the plan and the row lock (`verification_tokens.mail`). The
/// first issues the new link; the second, judging the row it then locks, mails that same link
/// again. The link mailed first stays valid, and the allowance counted two new links for one
/// (stricter, never more). `SQLite` serializes the two transactions from `BEGIN IMMEDIATE`, so
/// the second cannot plan before the first commits.
#[cfg(feature = "database-container-tests")]
pub(super) async fn concurrent_resends_share_one_link(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let flow = VerificationSubject::flow(&[9; 32]);
    let earlier = mail_flow(&db, &store, &flow).await;
    clock.set(T0 + 300);

    let scenario = Scenario::new();
    let point = scenario.arm("verification_tokens.mail").expect("arm");
    let mut connections = independent_connections(&database, 2).await;
    let resend = |connection: DatabaseConnection| {
        let (store, flow) = (store.clone(), flow.clone());
        async move {
            let outcome = anonymous!(&connection, |token| async {
                let plan = store.plan_link_in(&token, &RESET, &flow, None).await?;
                let planned = plan.mailing();
                let issued = store.mail_link_in(&token, plan, ttl(600)).await?;
                Ok::<_, VerificationStoreError>((planned, issued))
            });
            connection.close().await.expect("close");
            outcome
        }
    };
    let first = scenario.spawn("first", resend(connections.remove(0)));
    let first_planned = point.reached().await.expect("the first resend planned");
    let second = scenario.spawn("second", resend(connections.remove(0)));
    let second_planned = point.reached().await.expect("the second resend planned");
    first_planned.release();
    let (first_plan, first) = first.join().await.expect("first").expect("mail");
    second_planned.release();
    let (second_plan, second) = second.join().await.expect("second").expect("mail");

    assert_eq!(
        (first_plan, second_plan),
        (Mailing::New, Mailing::New),
        "both planned a new link"
    );
    assert_eq!(first.mailing(), Mailing::New, "the first issued it");
    assert_eq!(
        second.mailing(),
        Mailing::Again,
        "the second mailed it again, judged on the locked row"
    );
    assert_eq!(second.secret().expose(), first.secret().expose());
    assert_eq!(second.secret().expose(), first.secret().expose());
    assert_ne!(first.secret().expose(), earlier.secret().expose());
    assert!(
        store
            .find_link(&RESET, first.secret())
            .await
            .expect("find")
            .is_some(),
        "the link mailed first stays valid"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Plans a link for the flow `flow` in an anonymous transaction.
async fn plan_flow(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    flow: &VerificationSubject,
) -> LinkPlan {
    anonymous!(db, |token| store.plan_link_in(&token, &RESET, flow, None)).expect("plan")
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
