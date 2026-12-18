//! The request rows of the design (§3.2, §3.3): who gets which link, and the allowance.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::flows::PasswordReset;

use super::reset::{confirm_reset, reset_link};
use super::*;

/// A password reset mails a link to an account awaiting activation, unchecked, assumed or
/// proven; nothing to a disabled one, an unknown address, an account
/// without a profile or one the product does not admit. Every mail is audited in the same
/// transaction and takes one slot of the allowance; a request that mails nothing takes none.
pub(super) async fn password_reset_rows(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let states = [
        (1, "awaiting_activation", "active", true),
        (2, "unchecked", "active", true),
        (3, "assumed", "active", true),
        (4, "proven", "active", true),
        (6, "assumed", "disabled", false),
        (7, "assumed", "active", false),
        (8, "assumed", "active", false),
    ];
    for (id, standing, status, _) in states {
        seed(&world.db, id, standing, status).await;
    }
    world
        .hooks
        .0
        .no_profile
        .lock()
        .expect("profiles")
        .insert(AccountId::new(7));
    world
        .hooks
        .0
        .not_admitted
        .lock()
        .expect("admission")
        .insert(AccountId::new(8));
    let addresses: Vec<String> = (1..=8)
        .map(|id| format!("user{id}@example.com"))
        .chain(["nobody@example.com".to_owned()])
        .collect();
    let requests: Vec<(MailFlow, &str)> = addresses
        .iter()
        .map(|address| (MailFlow::PasswordReset, address.as_str()))
        .collect();
    deliver(&world, &requests).await;

    let mut mailed: Vec<String> = world
        .mails()
        .await
        .into_iter()
        .map(|sent| sent.to)
        .collect();
    mailed.sort();
    assert_eq!(
        mailed,
        (1..=4)
            .map(|id| format!("user{id}@example.com"))
            .collect::<Vec<_>>(),
        "AA, U, P are mailed; AC, D, no profile, not admitted and unknown are not"
    );
    assert!(
        world
            .mails()
            .await
            .iter()
            .all(|sent| sent.flow == MailFlow::PasswordReset && !sent.repeat)
    );
    let mut audited: Vec<i64> = world
        .audits()
        .await
        .iter()
        .map(|(_, id, _)| id.get())
        .collect();
    audited.sort_unstable();
    assert_eq!(audited, [1, 2, 3, 4], "every mail is audited");
    for (id, _, _, mailed) in states {
        assert_eq!(
            world.reset_slots(id).await,
            usize::from(mailed),
            "account {id}: a slot only for a mail"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The activation mail goes to an account awaiting activation only, by username or address.
pub(super) async fn activation_rows(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "awaiting_activation", "active").await;
    seed(&world.db, 2, "awaiting_activation", "active").await;
    seed(&world.db, 3, "assumed", "active").await;
    seed(&world.db, 4, "proven", "active").await;
    seed(&world.db, 5, "unchecked", "active").await;
    seed(&world.db, 6, "awaiting_activation", "disabled").await;
    deliver(
        &world,
        &[
            (MailFlow::Activation, "user1"),
            (MailFlow::Activation, "user2@example.com"),
            (MailFlow::Activation, "user3"),
            (MailFlow::Activation, "user4"),
            (MailFlow::Activation, "user5"),
            (MailFlow::Activation, "user6"),
        ],
    )
    .await;
    let mut mailed: Vec<String> = world
        .mails()
        .await
        .into_iter()
        .map(|sent| sent.to)
        .collect();
    mailed.sort();
    assert_eq!(
        mailed,
        ["user1@example.com", "user2@example.com"],
        "only accounts awaiting activation, by username or address"
    );
    assert!(
        world
            .mails()
            .await
            .iter()
            .all(|sent| sent.flow == MailFlow::Activation)
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A new link takes the new links' allowance (one an hour here); asking again while it is live
/// mails the same link and takes the repeats' (two a day); a third repeat is refused and mails
/// nothing.
pub(super) async fn the_allowance_of_new_links_and_repeats(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    // Each mail as it was queued: the next one supersedes it while it is unsent (#149).
    let mut queued = Vec::new();
    for minute in 0..4 {
        world.clock.set(at(T0 + 60 * minute));
        deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
        let mails = world.mails().await;
        if mails.len() > queued.len() {
            queued.push(mails.last().expect("a mail").clone());
        }
    }
    assert_eq!(
        queued.len(),
        3,
        "a new link, two repeats, then the allowance is used up"
    );
    assert_eq!(
        queued.iter().map(|sent| sent.repeat).collect::<Vec<_>>(),
        [false, true, true]
    );
    assert!(
        queued.iter().all(|sent| sent.link == queued[0].link),
        "the same link each time"
    );
    assert_eq!(
        world
            .mails()
            .await
            .iter()
            .map(|sent| sent.superseded)
            .collect::<Vec<_>>(),
        [true, true, false],
        "only the newest is left to send"
    );
    assert_eq!(
        world.reset_slots(1).await,
        3,
        "one new-link slot and two repeat slots"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The delivery composes its mail with the profile its admission locked, and a mail composed
/// outside a delivery — the "password changed" notice of the reset's confirmation — with `None`:
/// the product greets a delivery's mail by the profile and falls back for the rest.
pub(super) async fn a_delivery_composes_with_its_profile_and_a_notice_without(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "proven", "active").await;
    let link = reset_link(&world, "user1@example.com").await;
    assert_eq!(
        world
            .hooks
            .0
            .mail_profiles
            .lock()
            .expect("profiles")
            .clone(),
        [true],
        "the delivery composed the link with the profile its admission locked"
    );
    let (flows, _worker) = world.flows();
    assert!(matches!(
        confirm_reset(&flows, &link, "a brand new password").await,
        PasswordReset::Reset(_)
    ));
    assert_eq!(
        world
            .hooks
            .0
            .mail_profiles
            .lock()
            .expect("profiles")
            .clone(),
        [true, false],
        "the reset's own notice is composed with no profile"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
