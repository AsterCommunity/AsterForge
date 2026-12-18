//! The administrator's proof and its withdrawal of an account's address (#891).

use aster_forge_auth::flows::{EmailChangeConfirmation, EmailChangeRequest};

use super::*;

/// An administrator proves and unproves the address (47, #891): a prove stamps the time on any
/// standing (an awaiting one leaves its wait and window, so the upkeep leaves it alone) and
/// moves nothing else; an unprove of the proven account makes it unchecked, ends the sessions
/// (the account still signs in) and kills the outstanding reset link; either finds the account
/// so already: nothing to do. No notice is mailed.
pub async fn an_admin_proves_and_unproves_the_address(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 4, "proven", "active").await;
    deliver(&world, &[(MailFlow::PasswordReset, "user4@example.com")]).await;
    let link = super::activation::last_link(&world, "user4@example.com").await;
    let (flows, _worker) = world.flows();
    let prove = AdminChange::Prove;
    let unprove = AdminChange::Unprove;
    // Already proven: nothing to do.
    assert_eq!(
        administer(&world, &flows, 4, prove).await,
        (AdminOutcome::NothingToDo, false)
    );
    // The withdrawal ends the sessions and the reset link, and mails no notice.
    assert_eq!(
        administer(&world, &flows, 4, unprove).await,
        (AdminOutcome::Done, false)
    );
    let account = find_account(&world, 4).await;
    assert_eq!(account.standing(), EmailStanding::Unchecked);
    assert!(!account.standing().is_proven());
    assert_eq!(account.session_version().value(), 2, "the withdrawal");
    assert!(
        matches!(
            confirm_reset(&flows, &link, "a password of my own").await,
            aster_forge_auth::flows::PasswordReset::LinkNotValid
        ),
        "the link issued before the withdrawal stays dead"
    );
    // The unchecked standing still signs in: the withdrawal is no disabling.
    let sessions = sessions(&world).await;
    let (_, restriction) = sign_in(&world, &sessions, 4).await;
    assert_eq!(restriction, Restriction::None);
    // Nothing to withdraw the second time.
    assert_eq!(
        administer(&world, &flows, 4, unprove).await,
        (AdminOutcome::NothingToDo, false)
    );
    // The prove stamps the address proven again, without moving the version.
    assert_eq!(
        administer(&world, &flows, 4, prove).await,
        (AdminOutcome::Done, false)
    );
    let account = find_account(&world, 4).await;
    assert!(account.standing().is_proven());
    assert_eq!(account.session_version().value(), 2, "a prove ends nothing");
    assert_eq!(
        administer(&world, &flows, 4, prove).await,
        (AdminOutcome::NothingToDo, false)
    );
    // A prove of an account awaiting activation leaves the wait and its window, so the upkeep
    // keeps it.
    super::registration::registered(&world, "alice").await;
    let alice = super::registration::find(&world, "alice")
        .await
        .expect("alice")
        .id()
        .get();
    assert_eq!(
        administer(&world, &flows, alice, prove).await,
        (AdminOutcome::Done, false)
    );
    let account = find_account(&world, alice).await;
    assert_eq!(account.standing(), EmailStanding::Proven { at: at(T0) });
    assert_eq!(account.registration_expires_at(), None);
    world.clock.set(at(T0 + 3600));
    let removed = flows
        .delete_unactivated(NonZeroU32::new(100).expect("limit"))
        .await
        .expect("upkeep");
    assert_eq!(removed.accounts, 0, "{removed:?}");
    let audited: Vec<AccountEvent> = world
        .audits()
        .await
        .iter()
        .filter(|(event, _, _)| {
            matches!(
                event,
                AccountEvent::Administered(AdminAction::Prove | AdminAction::Unprove)
            )
        })
        .map(|(event, _, _)| *event)
        .collect();
    assert_eq!(
        audited,
        [
            AccountEvent::Administered(AdminAction::Unprove),
            AccountEvent::Administered(AdminAction::Prove),
            AccountEvent::Administered(AdminAction::Prove),
        ],
        "only the written changes are audited, the skipped ones not"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The withdrawal ends the email-change link mailed before it too (PR #892 review): a change to
/// the own address requested while the account was assumed, then proved and unproven by the
/// administrator, is not confirmable by its old link in a fresh session — nothing is proven
/// again, the account stays unchecked, and the change stays pending for the owner to cancel or
/// re-mail. The session the change was asked in ended with the withdrawal.
pub async fn an_unprove_ends_the_email_change_link(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 4, "assumed", "active").await;
    let sessions = sessions(&world).await;
    let (asked_token, _) = sign_in(&world, &sessions, 4).await;
    let proof = crate::email_change::proof_of(&sessions, &asked_token).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        crate::email_change::request(&flows, &proof, "user4@example.com").await,
        EmailChangeRequest::Sent
    );
    let link = crate::activation::last_link(&world, "user4@example.com").await;
    assert_eq!(
        administer(&world, &flows, 4, AdminChange::Prove).await,
        (AdminOutcome::Done, false)
    );
    assert_eq!(
        administer(&world, &flows, 4, AdminChange::Unprove).await,
        (AdminOutcome::Done, false)
    );
    let account = find_account(&world, 4).await;
    assert_eq!(account.standing(), EmailStanding::Unchecked);
    assert_eq!(
        crate::email_change::pending_of(&world, 4).await,
        Some("user4@example.com".to_owned()),
        "the change itself stays pending"
    );
    assert_eq!(
        sessions.live(&asked_token).await.expect("live").map(|_| ()),
        None,
        "the session the change was asked in ended with the withdrawal"
    );
    // A fresh session of the still-signable account cannot confirm the link mailed before the
    // withdrawal: nothing is proven again.
    let (new_token, restriction) = sign_in(&world, &sessions, 4).await;
    assert_eq!(restriction, Restriction::None);
    let proof = crate::email_change::proof_of(&sessions, &new_token).await;
    assert_eq!(
        crate::email_change::confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::LinkNotValid,
        "the link mailed before the withdrawal stays dead"
    );
    let account = find_account(&world, 4).await;
    assert_eq!(
        account.standing(),
        EmailStanding::Unchecked,
        "the old link proves nothing"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
