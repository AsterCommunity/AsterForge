//! The rest of K6: the product's address policy and the allowances of an email change, a reset
//! that recovers the account from a pending change, an administrator's new address, and a
//! confirmation that proves the account's own address (#865).
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::EmailStanding;
use aster_forge_auth::flows::{
    AdminOutcome, EmailChangeConfirmation, EmailChangeRequest, PasswordReset,
};
use aster_forge_validation::email::NormalizedEmail;

use super::activation::last_link;
use super::admin::{administer, find_account, sessions};
use super::email_change::{
    change_links, confirm, generous_policy, links_of, pending_of, request, sent_to, signed_in,
};
use super::reset::{confirm_reset, reset_link};
use super::*;

/// The product refuses an address: audited, nothing pending. The account's allowance (one new link
/// an hour here) answers `Limited` to the next new address, with nothing written.
pub(super) async fn the_policy_and_the_allowance_decide(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 51, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 51).await;
    let (flows, _worker) = world.flows();
    world.hooks.0.refuse_address.store(true, Ordering::SeqCst);
    assert_eq!(
        request(&flows, &proof, "blocked51@example.com").await,
        EmailChangeRequest::Refused
    );
    world.hooks.0.refuse_address.store(false, Ordering::SeqCst);
    assert_eq!(pending_of(&world, 51).await, None);
    assert!(
        world
            .audits()
            .await
            .iter()
            .any(|(event, id, _)| { *event == AccountEvent::EmailChangeRefused && id.get() == 51 })
    );
    assert_eq!(
        request(&flows, &proof, "one51@example.com").await,
        EmailChangeRequest::Sent
    );
    assert!(matches!(
        request(&flows, &proof, "two51@example.com").await,
        EmailChangeRequest::Limited { .. }
    ));
    assert_eq!(
        pending_of(&world, 51).await.as_deref(),
        Some("one51@example.com"),
        "nothing written by the limited request"
    );
    // The new address has an allowance of its own: another account asking for it within the
    // hour is answered alike, and writes alike, but mails it nothing.
    seed(&world.db, 57, "proven", "active").await;
    let other = signed_in(&world, &sessions, 57).await;
    assert_eq!(
        request(&flows, &other, "one51@example.com").await,
        EmailChangeRequest::Sent
    );
    assert_eq!(
        pending_of(&world, 57).await.as_deref(),
        Some("one51@example.com")
    );
    assert_eq!(
        world
            .mails()
            .await
            .iter()
            .filter(|sent| sent.to == "one51@example.com")
            .count(),
        1,
        "the address's allowance is used up"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A reset ends a pending change (its address and link) and tells the product
/// (`account_recovered_in`), proven or not.
pub(super) async fn a_reset_ends_a_pending_change(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 52, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 52).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        request(&flows, &proof, "intruder@example.com").await,
        EmailChangeRequest::Sent
    );
    let change = last_link(&world, "intruder@example.com").await;
    let reset = reset_link(&world, "user52@example.com").await;
    assert!(matches!(
        confirm_reset(&flows, &reset, "the owner's new password").await,
        PasswordReset::Reset(_)
    ));
    assert_eq!(pending_of(&world, 52).await, None);
    assert_eq!(
        *world.hooks.0.recovered.lock().expect("recovered"),
        [(AccountId::new(52), ResetCredentials::Kept)]
    );
    // The owner's review of what keeps access, done (a reset makes it due).
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET access_review_due = FALSE WHERE id = 52"
        ))
        .await
        .expect("reviewed");
    let fresh = signed_in(&world, &sessions, 52).await;
    assert_eq!(
        confirm(&flows, &change, &fresh).await,
        EmailChangeConfirmation::LinkNotValid,
        "the intruder's change died with the reset"
    );
    assert_eq!(find_account(&world, 52).await.email(), "user52@example.com");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An administrator's new address: assumed, nothing pending, every session ended, the change and
/// reset links ended, the former address notified; another account's address is refused with
/// nothing written.
pub(super) async fn an_administrator_changes_the_address(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 53, "proven", "active").await;
    seed(&world.db, 54, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 53).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        request(&flows, &proof, "pending53@example.com").await,
        EmailChangeRequest::Sent
    );
    let change = last_link(&world, "pending53@example.com").await;
    let reset = reset_link(&world, "user53@example.com").await;
    let taken = NormalizedEmail::parse("user54@example.com").expect("address");
    assert_eq!(
        administer(&world, &flows, 53, AdminChange::Email(&taken))
            .await
            .0,
        AdminOutcome::EmailTaken
    );
    assert_eq!(find_account(&world, 53).await.session_version().value(), 1);
    let new = NormalizedEmail::parse("admin53@example.com").expect("address");
    assert_eq!(
        administer(&world, &flows, 53, AdminChange::Email(&new)).await,
        (AdminOutcome::Done, true)
    );
    let account = find_account(&world, 53).await;
    assert_eq!(account.email(), "admin53@example.com");
    assert_eq!(account.standing(), EmailStanding::Assumed);
    assert_eq!(account.session_version().value(), 2, "every session ended");
    assert_eq!(pending_of(&world, 53).await, None);
    assert_eq!(
        change_links(&world, 53).await,
        0,
        "the pending change's link is gone"
    );
    assert_eq!(
        links_of(&world, 53, &aster_forge_auth::flows::PASSWORD_RESET).await,
        0,
        "the reset link is gone, not only dead for its old address"
    );
    assert_eq!(
        sent_to(&world, "email_changed").await,
        ["user53@example.com"]
    );
    assert!(matches!(
        confirm_reset(&flows, &reset, "a new password").await,
        PasswordReset::LinkNotValid
    ));
    let fresh = signed_in(&world, &sessions, 53).await;
    // The change is over: a resend reports nothing pending and mails no link for the old
    // target.
    let mailed = outbox_rows(&world).await;
    assert_eq!(
        flows
            .resend_email_change(&fresh, &REQUEST, &"resend")
            .await
            .expect("resend"),
        EmailChangeRequest::NothingPending,
        "the administrator's change ended the pending one"
    );
    assert_eq!(
        outbox_rows(&world).await,
        mailed,
        "no link for the ended change's target"
    );
    assert_eq!(
        confirm(&flows, &change, &fresh).await,
        EmailChangeConfirmation::LinkNotValid,
        "the pending change ended"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A confirmed address moved by another path than the flow's — one that does not end the change,
/// as the lifecycle does for an administrator's change, so the change stands for any path like
/// it: the link confirms nothing, is not consumed, and writes nothing; with the address the one
/// it was asked for again, the very link confirms.
pub(super) async fn a_moved_confirmed_address_refuses_its_change_link(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 61, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 61).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        request(&flows, &proof, "new61@example.com").await,
        EmailChangeRequest::Sent
    );
    let link = last_link(&world, "new61@example.com").await;
    // Another path moves the confirmed address without ending the change. The link was asked
    // for `user61@example.com`.
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET email = 'elsewhere61@example.com' WHERE id = 61"
        ))
        .await
        .expect("moved elsewhere");
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::LinkNotValid,
        "the change was asked for another address"
    );
    assert_eq!(
        find_account(&world, 61).await.email(),
        "elsewhere61@example.com",
        "the refusal wrote nothing"
    );
    assert_eq!(
        change_links(&world, 61).await,
        1,
        "the link is not consumed"
    );
    // Unconsumed and unforgotten: with the address the one it was asked for again, the very
    // link confirms.
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET email = 'user61@example.com' WHERE id = 61"
        ))
        .await
        .expect("restored");
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::Changed
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A resend of a change whose confirmed address has moved elsewhere: nothing to mail again,
/// nothing written — the link and the pending change stay. A link issued without a binding (one
/// this fix predates) has nothing to mail again: the binding is what ties the link to the
/// confirmed address, and without it neither a confirm nor a resend vouches for the change.
pub(super) async fn a_moved_confirmed_address_leaves_a_resend_nothing_to_mail(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 62, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 62).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        request(&flows, &proof, "new62@example.com").await,
        EmailChangeRequest::Sent
    );
    let link = last_link(&world, "new62@example.com").await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET email = 'elsewhere62@example.com' WHERE id = 62"
        ))
        .await
        .expect("moved elsewhere");
    let mailed = outbox_rows(&world).await;
    assert_eq!(
        flows
            .resend_email_change(&proof, &REQUEST, &"resend")
            .await
            .expect("resend"),
        EmailChangeRequest::NothingPending,
        "nothing to mail again for another address's change"
    );
    assert_eq!(outbox_rows(&world).await, mailed, "nothing was mailed");
    assert_eq!(
        pending_of(&world, 62).await.as_deref(),
        Some("new62@example.com"),
        "the change stays, for the owner to cancel or a new request to replace"
    );
    assert_eq!(
        change_links(&world, 62).await,
        1,
        "the row stays; the confirm leg below proves it was not consumed"
    );
    // A link whose row carries no binding is not a change the resend can vouch for: the binding
    // is what ties it to the confirmed address, so without one nothing is pending to mail.
    world
        .db
        .execute_sql(
            "UPDATE aster_forge_auth_verification_tokens SET binding = NULL \
             WHERE subject = 'account:62'",
        )
        .await
        .expect("unbound");
    let confirmed = confirm(&flows, &link, &proof).await;
    assert!(
        matches!(confirmed, EmailChangeConfirmation::LinkNotValid),
        "an unbound link confirms nothing, and is not consumed: {confirmed:?}"
    );
    assert_eq!(
        change_links(&world, 62).await,
        1,
        "the refused confirm leaves the row in place"
    );
    assert_eq!(
        flows
            .resend_email_change(&proof, &REQUEST, &"resend")
            .await
            .expect("resend"),
        EmailChangeRequest::NothingPending,
        "an unbound link is nothing to mail again"
    );
    assert_eq!(
        outbox_rows(&world).await,
        mailed,
        "still nothing was mailed"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A resend of a change whose link has expired while its binding still matches the account's
/// address: a fresh, bound link within the allowance (`Sent`), which confirms — the pending
/// change is still the one to mail, whatever happened to the link already out. A link that
/// expired carrying no binding is still nothing to mail again.
pub(super) async fn an_expired_bound_link_is_mailed_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 63, "proven", "active").await;
    seed(&world.db, 64, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 63).await;
    let (flows, _worker) = world.flows_with(generous_policy());
    assert_eq!(
        request(&flows, &proof, "new63@example.com").await,
        EmailChangeRequest::Sent
    );
    let mailed = outbox_rows(&world).await;
    let backend = world.db.get_database_backend();
    let placeholder = if backend == DatabaseBackend::Postgres {
        "$1"
    } else {
        "?"
    };
    // The link expires; the change is still bound to the address it was asked from.
    world
        .db
        .execute_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "UPDATE aster_forge_auth_verification_tokens \
                 SET expires_at = {placeholder} WHERE subject = 'account:63'"
            ),
            [at(T0 - 1).into()],
        ))
        .await
        .expect("expired");
    assert_eq!(
        flows
            .resend_email_change(&proof, &REQUEST, &"resend")
            .await
            .expect("resend"),
        EmailChangeRequest::Sent,
        "an expired link's change is still the pending one to mail"
    );
    assert_eq!(
        outbox_rows(&world).await,
        mailed + 1,
        "the fresh link is mailed"
    );
    assert_eq!(
        change_links(&world, 63).await,
        1,
        "the new issue superseded the expired one"
    );
    assert_eq!(
        pending_of(&world, 63).await.as_deref(),
        Some("new63@example.com")
    );
    let fresh = last_link(&world, "new63@example.com").await;
    assert_eq!(
        confirm(&flows, &fresh, &proof).await,
        EmailChangeConfirmation::Changed,
        "the reissued link carries the binding, and confirms"
    );
    assert_eq!(find_account(&world, 63).await.email(), "new63@example.com");
    // A link that expired carrying no binding has nothing to mail again.
    let other = signed_in(&world, &sessions, 64).await;
    assert_eq!(
        request(&flows, &other, "new64@example.com").await,
        EmailChangeRequest::Sent
    );
    let mailed = outbox_rows(&world).await;
    world
        .db
        .execute_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "UPDATE aster_forge_auth_verification_tokens \
                 SET expires_at = {placeholder}, binding = NULL WHERE subject = 'account:64'"
            ),
            [at(T0 - 1).into()],
        ))
        .await
        .expect("expired, unbound");
    assert_eq!(
        flows
            .resend_email_change(&other, &REQUEST, &"resend")
            .await
            .expect("resend"),
        EmailChangeRequest::NothingPending,
        "an expired link with no binding is nothing to mail again"
    );
    assert_eq!(
        outbox_rows(&world).await,
        mailed,
        "nothing was mailed for the unbound change"
    );
    assert_eq!(
        pending_of(&world, 64).await.as_deref(),
        Some("new64@example.com"),
        "the change stays, for the owner to cancel or replace"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// How many mails of any template are in the outbox.
async fn outbox_rows(world: &World) -> i64 {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT COUNT(*) FROM aster_forge_mail_outbox",
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count")
}

/// An email change asked for the account's own unproven address (to prove it) and confirmed:
/// `Proven`, the address proven and unchanged, nothing pending, the proof audited and no
/// `EmailChanged`, no mail at all, the link spent (#865).
pub(super) async fn confirming_the_own_address_proves_it_without_a_change_notice(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 58, "assumed", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 58).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        request(&flows, &proof, "user58@example.com").await,
        EmailChangeRequest::Sent
    );
    let link = last_link(&world, "user58@example.com").await;
    let mailed = outbox_rows(&world).await;
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::Proven
    );
    let account = find_account(&world, 58).await;
    assert!(account.standing().is_proven());
    assert_eq!(account.email(), "user58@example.com");
    assert_eq!(pending_of(&world, 58).await, None);
    let audits = world.audits().await;
    let audited = |event| {
        audits
            .iter()
            .any(|(audited, id, _)| *audited == event && id.get() == 58)
    };
    assert!(
        audited(AccountEvent::ProvenByEmailChange),
        "the proof is audited"
    );
    assert!(!audited(AccountEvent::EmailChanged), "no change is audited");
    assert!(
        sent_to(&world, "email_changed").await.is_empty(),
        "no change notice"
    );
    assert_eq!(outbox_rows(&world).await, mailed, "nothing was mailed");
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::LinkNotValid,
        "spent"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The own address typed in another case is the own address: the request stores it canonical
/// (`NormalizedEmail`, the form the account's address and its unique key have), so the link goes
/// to the account's address and its confirmation proves it, as `Proven` (#865).
pub(super) async fn the_own_address_typed_in_another_case_is_proven(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 59, "assumed", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 59).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        request(&flows, &proof, "User59@Example.COM").await,
        EmailChangeRequest::Sent
    );
    assert_eq!(
        pending_of(&world, 59).await.as_deref(),
        Some("user59@example.com"),
        "stored canonical"
    );
    let link = last_link(&world, "user59@example.com").await;
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::Proven
    );
    let account = find_account(&world, 59).await;
    assert!(account.standing().is_proven());
    assert_eq!(account.email(), "user59@example.com");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
