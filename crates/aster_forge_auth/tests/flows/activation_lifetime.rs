//! How long an activation link lives (#827): one registration window, the policy's when the link
//! is mailed, and never past the account's own window end. The policy has no lifetime of its own
//! for it.

use aster_forge_auth::flows::Activation;

use super::activation::confirm;
use super::registration::{PASSWORD, find, mails_of, registered};
use super::*;

/// The flows' policy with an activation allowance that takes a second new link within the hour,
/// and the default registration window (a day, longer than the tests' accounts were given).
fn resending_policy() -> FlowPolicy {
    let links = || {
        MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            LinkAllowances::new(allowance(&[(4, 3600)]), allowance(&[(4, 86_400)])),
        )
    };
    FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        MailPolicies {
            password_reset: links(),
            activation: LinkAllowances::new(allowance(&[(4, 3600)]), allowance(&[(4, 86_400)])),
            email_change: links(),
        },
        #[cfg(feature = "mfa")]
        email_codes(),
        allowance(&[(1, 3600), (3, 86_400)]),
        super::product_hooks::origins(),
    )
}

/// An activation link ends with the account's registration window: one mailed late in it is
/// capped at the window's end (not a whole window from now), the link no longer activates once
/// it passed, and no link is mailed after it.
pub(super) async fn activation_links_end_with_the_window(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    world.clock.set(at(T0 + 2000));
    let (resending, worker) = world.flows_with(resending_policy());
    let running = start(worker);
    resending
        .request_activation("alice", &REQUEST, "request")
        .expect("queued");
    running.drain().await;
    let resent = world
        .mails()
        .await
        .into_iter()
        .rev()
        .find(|sent| sent.flow == MailFlow::Activation)
        .expect("a mail");
    assert!(
        !resent.repeat,
        "a new link: less than half the old one was left"
    );
    assert_eq!(
        resent.expires_at,
        Some(at(T0 + 3600)),
        "capped at the window's end, not an hour from now"
    );
    world.clock.set(at(T0 + 3600));
    let (flows, _worker) = world.flows();
    assert!(
        matches!(
            confirm(&flows, &resent.link, PASSWORD).await,
            Activation::LinkNotValid
        ),
        "the link ended with the window"
    );
    let mailed = mails_of(&world, MailFlow::Activation, "alice@example.com").await;
    let profile_locks = world.hooks.0.profile_locks.load(Ordering::SeqCst);
    // The resend policy's allowance takes another new link: only the window refuses it.
    let (resending, worker) = world.flows_with(resending_policy());
    let running = start(worker);
    resending
        .request_activation("alice", &REQUEST, "request")
        .expect("queued");
    running.drain().await;
    assert_eq!(
        mails_of(&world, MailFlow::Activation, "alice@example.com").await,
        mailed,
        "no link after the window: the account awaits its removal"
    );
    assert_eq!(
        world.hooks.0.profile_locks.load(Ordering::SeqCst),
        profile_locks,
        "refused before the product's hooks, not by a link that cannot be issued"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A window change applies to the links mailed after it: alice registered under the tests' hour,
/// the window is then cut to ten minutes, and her live link, mailed again, now ends ten minutes
/// from that mailing (a repeat may only shorten a link), while her account keeps the end it was
/// given.
pub(super) async fn a_window_change_applies_to_later_links(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    let window_ends = find(&world, "alice")
        .await
        .and_then(|account| account.registration_expires_at())
        .expect("a registration window");
    assert_eq!(window_ends, at(T0 + 3600));
    world.clock.set(at(T0 + 60));
    let (resending, worker) = world.flows_with(
        policy(PasswordSignIn::Enabled).with_registration_window(RegistrationWindow::secs::<600>()),
    );
    let running = start(worker);
    resending
        .request_activation("alice", &REQUEST, "request")
        .expect("queued");
    running.drain().await;
    let resent = world
        .mails()
        .await
        .into_iter()
        .rev()
        .find(|sent| sent.flow == MailFlow::Activation)
        .expect("a mail");
    assert!(resent.repeat, "her live link, mailed again");
    assert_eq!(
        resent.expires_at,
        Some(at(T0 + 660)),
        "ten minutes from its mailing, the window now"
    );
    assert_eq!(
        find(&world, "alice")
            .await
            .and_then(|account| account.registration_expires_at()),
        Some(window_ends),
        "the account keeps its window"
    );
    world.clock.set(at(T0 + 660));
    let (flows, _worker) = world.flows();
    assert!(
        matches!(
            confirm(&flows, &resent.link, PASSWORD).await,
            Activation::LinkNotValid
        ),
        "the link ended ten minutes after it was mailed"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
