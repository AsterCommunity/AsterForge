//! When a step that wrote nothing clears the sign-in's cookie: only once nothing live is bound to
//! it any more, and only the cookie of the flow it names. A committed step clears from its own
//! row (the other test files check those answers).
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::link::session_of;
use super::mail_step::{assert_clears_the_browser, browser, mails};
use super::*;
use crate::cookies::{CookieHeaders, CookieIntent};
use crate::external::sign_in::start::LOGIN_FLOW_SECS;
use crate::external::sign_in::{
    LinkCompletion, MailStepConfirmation, MailStepRequest, NotLinked, PendingLink,
};
use crate::testing::SecondsClock;

/// Another browser: only a cookie of its own (`other`).
fn other_browser() -> CookieHeaders<'static> {
    CookieHeaders::new(
        &["__Host-aster-forge-external-sign-in-0=other"],
        crate::cookies::tests::https(),
    )
}

/// A callback of `state` taken with `cookies` that takes nothing: its cookies.
async fn replay(world: &World, state: &str, cookies: CookieHeaders<'_>) -> Vec<CookieIntent> {
    let answered = world
        .flows
        .begin_callback(state, cookies)
        .await
        .expect("callback");
    assert!(answered.answer.is_none(), "nothing taken");
    answered.cookies
}

/// A replayed callback URL (Back, a reload) clears its cookie only once nothing live is bound to
/// it: not while the pending flow its callback left runs (the mail step still checks the cookie),
/// then once that flow is spent, and after a callback that signed in; never another browser's
/// cookie, nor for an unknown state.
pub(super) async fn a_replayed_callback_clears_only_a_spent_cookie(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let state = start(&world, PROVIDER).await;
    let callback = take_callback(&world, &state).await.expect("taken");
    let answered = world
        .flows
        .finish_callback(
            callback,
            &profile("r1", Some("ray@mail.example"), Unverified),
            &"cb",
        )
        .await
        .expect("finish");
    let ExternalSignIn::VerificationRequired { link, .. } = answered.answer else {
        panic!("the mail step, not {:?}", answered.answer);
    };
    assert!(
        answered.cookies.is_empty(),
        "the mail step checks the cookie"
    );
    assert!(
        replay(&world, &state, browser()).await.is_empty(),
        "the pending flow the callback left keeps the cookie"
    );
    assert_eq!(replay(&world, &state, other_browser()).await, []);
    assert_eq!(replay(&world, "unknown", browser()).await, []);

    let declined = world
        .flows
        .decline_link(&link, browser())
        .await
        .expect("decline");
    assert_clears_the_browser(&declined.cookies);
    assert_clears_the_browser(&replay(&world, &state, browser()).await);
    assert_eq!(replay(&world, &state, other_browser()).await, []);

    // A callback that signed in left nothing on its binding.
    let signed = start(&world, PROVIDER).await;
    let callback = take_callback(&world, &signed).await.expect("taken");
    let answered = world
        .flows
        .finish_callback(
            callback,
            &profile("r2", Some("rex@corp.example"), Verified),
            &"cb",
        )
        .await
        .expect("finish");
    assert!(
        matches!(answered.answer, ExternalSignIn::SignedIn { .. }),
        "{:?}",
        answered.answer
    );
    assert_clears_the_browser(&answered.cookies);
    assert_clears_the_browser(&replay(&world, &signed, browser()).await);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A login flow nobody took ends at its expiry: its callback clears the cookie.
pub(super) async fn an_expired_login_flow_clears_its_cookie(backend: Backend) {
    let (database, db) = backend.open().await;
    let t0 = 1_900_000_000;
    let clock = SecondsClock::at(t0);
    let world = world_clocked(
        db,
        UsernamePolicy::ASCII_4_TO_16,
        clock.clone(),
        clock.clone(),
    )
    .await;
    let unused = start(&world, PROVIDER).await;
    clock.set(t0 + i64::from(LOGIN_FLOW_SECS));
    assert_clears_the_browser(&replay(&world, &unused, browser()).await);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The mail step's request, from `cookies`.
async fn ask(
    world: &World,
    link: &PendingLink,
    cookies: CookieHeaders<'_>,
) -> (MailStepRequest, Vec<CookieIntent>) {
    let answered = world
        .flows
        .request_email_verification(link, cookies, "pia@mail.example", &REQUEST, &"ask")
        .await
        .expect("ask");
    (answered.answer, answered.cookies)
}

/// The mail step's confirmation, from `cookies`.
async fn confirm(
    world: &World,
    secret: &str,
    link: &PendingLink,
    cookies: CookieHeaders<'_>,
) -> (MailStepConfirmation, Vec<CookieIntent>) {
    let answered = world
        .flows
        .confirm_email_verification(secret, link, cookies, &"confirm")
        .await
        .expect("confirm");
    (answered.answer, answered.cookies)
}

/// The mail step's "start again", the confirmation's "paste it in the starting window" and the
/// link page's "not linked" wrote nothing: each clears its cookie once its flow is spent, in the
/// browser that started it, and never another browser's cookie while the flow runs or after.
pub(super) async fn steps_that_wrote_nothing_clear_only_a_spent_flow(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let link = super::mail_step::pending(&world, "p1", "pia@mail.example").await;
    let (sent, cookies) = ask(&world, &link, browser()).await;
    assert_eq!(sent, MailStepRequest::Sent);
    assert_eq!(cookies, []);
    let secret = mails(&world)
        .pop()
        .and_then(|mail| mail.link)
        .expect("a link");

    // Live: another browser's steps clear nothing.
    assert_eq!(
        ask(&world, &link, other_browser()).await,
        (MailStepRequest::StartAgain, Vec::new())
    );
    let (answer, cookies) = confirm(&world, &secret, &link, other_browser()).await;
    assert!(matches!(
        answer,
        MailStepConfirmation::PasteInStartingWindow
    ));
    assert_eq!(cookies, []);

    // Spent (declined): the starting browser's cookie clears, another browser's never.
    let declined = world
        .flows
        .decline_link(&link, browser())
        .await
        .expect("decline");
    assert_clears_the_browser(&declined.cookies);
    let (answer, cookies) = ask(&world, &link, browser()).await;
    assert_eq!(answer, MailStepRequest::StartAgain);
    assert_clears_the_browser(&cookies);
    let (answer, cookies) = confirm(&world, &secret, &link, browser()).await;
    assert!(matches!(
        answer,
        MailStepConfirmation::PasteInStartingWindow
    ));
    assert_clears_the_browser(&cookies);
    assert_eq!(
        ask(&world, &link, other_browser()).await,
        (MailStepRequest::StartAgain, Vec::new())
    );

    // The link page.
    let owner = account_by(&world, "user4@example.com").await;
    let to_link = match finish(&world, &profile("p2", Some("user4@example.com"), Verified)).await {
        ExternalSignIn::SignInToLink { link, .. } => link,
        other => panic!("the link page, not {other:?}"),
    };
    let by = session_of(&world, &owner, 0).await;
    let refused = world
        .flows
        .complete_link(&by, &to_link, other_browser(), &"link")
        .await
        .expect("complete");
    assert_eq!(
        refused.answer,
        LinkCompletion::NotLinked(NotLinked::Expired)
    );
    assert!(refused.cookies.is_empty(), "the flow runs");
    let declined = world
        .flows
        .decline_link(&to_link, browser())
        .await
        .expect("decline");
    assert_clears_the_browser(&declined.cookies);
    let after_decline = world
        .flows
        .complete_link(&by, &to_link, browser(), &"link")
        .await
        .expect("complete");
    assert_eq!(
        after_decline.answer,
        LinkCompletion::NotLinked(NotLinked::Expired)
    );
    assert_clears_the_browser(&after_decline.cookies);
    world.db.close().await.expect("close");
    database.cleanup().await;
}
