//! The browser's sign-in cookie (#708): the cookie's `Max-Age` (`COOKIE_MAX_AGE`)
//! outlives every step that checks the cookie, each taken at the latest moment it can come.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::mail_step::{browser, flow_times, mails};
use super::*;
use crate::cookies::{CookieHeaders, CookieTransport};
use crate::external::sign_in::mail_step::STEP_CAP_SECS;
use crate::external::sign_in::start::{COOKIE_MAX_AGE, LOGIN_FLOW_SECS};
use crate::external::sign_in::{LinkCompletion, MailStepConfirmation, MailStepRequest};
use crate::external::testing::SecondsClock;

/// When the sign-in starts, in Unix seconds.
const T0: i64 = 1_900_000_000;
const MICROS: i64 = 1_000_000;

/// The cookie set at the start lives `COOKIE_MAX_AGE`: the callback at the login flow's last
/// microsecond, then every ask of the mail step at the pending flow's last microsecond (each keeps
/// it alive, never past the cap), then the confirmation at its last microsecond all come before
/// the cookie ends. A lifetime of the login flow alone (the old `expires_at`) ends before the
/// first ask.
pub(super) async fn the_cookie_outlives_every_step_that_checks_it(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let world = world_clocked(
        db,
        UsernamePolicy::ASCII_4_TO_16,
        clock.clone(),
        clock.clone(),
    )
    .await;
    let max_age = i64::try_from(COOKIE_MAX_AGE.as_micros()).expect("micros");
    let cookie_ends = T0 * MICROS + max_age;
    assert_eq!(
        max_age,
        i64::from(LOGIN_FLOW_SECS + STEP_CAP_SECS) * MICROS,
        "the login flow's wait and the pending flow's cap"
    );

    let state = start(&world, PROVIDER).await;
    clock.set(T0 + i64::from(LOGIN_FLOW_SECS));
    clock.advance_micros(-1);
    let mut now = T0 * MICROS + i64::from(LOGIN_FLOW_SECS) * MICROS - 1;
    let callback = take_callback(&world, &state)
        .await
        .expect("the callback at the login flow's last microsecond");
    let ExternalSignIn::VerificationRequired { link, .. } = world
        .flows
        .finish_callback(
            callback,
            &profile(
                "c1",
                Some("kim@mail.example"),
                EmailVerification::Unverified,
            ),
            &"callback",
        )
        .await
        .expect("finish")
        .answer
    else {
        panic!("the mail step");
    };
    assert!(now < cookie_ends, "the callback");

    let (created, mut expires) = flow_times(&world, &link).await;
    assert_eq!(created, now, "the pending flow starts at the callback");
    // The identity's allowance takes three asks a day: each at the flow's last microsecond.
    for ask in 1..=3 {
        clock.advance_micros(expires - 1 - now);
        now = expires - 1;
        assert_eq!(
            world
                .flows
                .request_email_verification(&link, browser(), "kim@mail.example", &REQUEST, &"ask")
                .await
                .expect("ask")
                .answer,
            MailStepRequest::Sent,
            "ask {ask} at the flow's last microsecond"
        );
        assert!(now < cookie_ends, "ask {ask}");
        expires = flow_times(&world, &link).await.1;
        assert!(
            expires <= created + i64::from(STEP_CAP_SECS) * MICROS,
            "never past the cap"
        );
    }
    assert!(
        expires <= cookie_ends,
        "the flow ends before the cookie does"
    );

    clock.advance_micros(expires - 1 - now);
    now = expires - 1;
    let secret = mails(&world)
        .pop()
        .and_then(|mail| mail.link)
        .expect("the last link");
    assert!(
        matches!(
            world
                .flows
                .confirm_email_verification(&secret, &link, browser(), &"confirm")
                .await
                .expect("confirm")
                .answer,
            MailStepConfirmation::SignedIn { .. }
        ),
        "the confirmation at the flow's last microsecond"
    );
    assert!(now < cookie_ends, "the confirmation");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The link page checks the cookie too: a sign-in whose address has an account, its callback at
/// the login flow's last microsecond, shows and completes the link page at its pending flow's
/// last microsecond, before the cookie ends.
pub(super) async fn the_link_page_at_the_last_microsecond(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let world = world_clocked(
        db,
        UsernamePolicy::ASCII_4_TO_16,
        clock.clone(),
        clock.clone(),
    )
    .await;
    let cookie_ends = T0 * MICROS + i64::try_from(COOKIE_MAX_AGE.as_micros()).expect("micros");
    let owner = account_by(&world, "user4@example.com").await;
    let state = start(&world, PROVIDER).await;
    clock.set(T0 + i64::from(LOGIN_FLOW_SECS));
    clock.advance_micros(-1);
    let callback = take_callback(&world, &state)
        .await
        .expect("the callback at the login flow's last microsecond");
    let ExternalSignIn::SignInToLink { link, .. } = world
        .flows
        .finish_callback(
            callback,
            &profile("c3", Some("user4@example.com"), EmailVerification::Verified),
            &"callback",
        )
        .await
        .expect("finish")
        .answer
    else {
        panic!("the link page");
    };
    let (_, expires) = flow_times(&world, &link).await;
    let last = expires - 1;
    assert!(last < cookie_ends, "within the cookie");
    clock.set(last.div_euclid(MICROS));
    clock.advance_micros(last.rem_euclid(MICROS));
    let signed_in = chrono::DateTime::from_timestamp_micros(last).expect("time");
    let session = super::link::session_at(&world, &owner, signed_in).await;
    assert!(
        world
            .flows
            .describe_link(&session, &link, browser())
            .await
            .expect("describe")
            .is_some(),
        "shown at the pending flow's last microsecond"
    );
    assert!(
        matches!(
            world
                .flows
                .complete_link(&session, &link, browser(), &"link")
                .await
                .expect("complete")
                .answer,
            LinkCompletion::Linked
        ),
        "completed at the pending flow's last microsecond"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Checked against the last eight (`MAX_COOKIES_CHECKED`) cookies, in the request's order: the newest
/// sign-in's cookie, after eight older ones, is found; first among nine, it is not.
pub(super) async fn the_newest_cookie_is_checked(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let older = ["o1", "o2", "o3", "o4", "o5", "o6", "o7", "o8"];
    assert_eq!(older.len(), crate::cookies::MAX_COOKIES_CHECKED);
    let newest_last: Vec<&str> = older.iter().copied().chain(["browser"]).collect();
    let newest_first: Vec<&str> = ["browser"].into_iter().chain(older).collect();
    let take = |state: String, proofs: Vec<&'static str>| {
        let flows = world.flows.clone();
        async move {
            flows
                .begin_callback(
                    &state,
                    CookieHeaders::new(&[cookie_header(&proofs).as_str()], CookieTransport::Https),
                )
                .await
                .expect("callback")
                .answer
                .is_some()
        }
    };
    let state = start(&world, PROVIDER).await;
    assert!(
        !take(state.clone(), newest_first).await,
        "a ninth cookie from the end is not checked"
    );
    assert!(
        take(state, newest_last).await,
        "the newest, after eight older ones"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A callback taken in time but decided after the login flow's deadline (a slow exchange with the
/// provider) leaves no pending flow: [`ExternalRejection::LoginExpired`], nothing written; the
/// pending flow would otherwise live up to 60 minutes past a cookie set at the start. Decided one
/// microsecond before the deadline, it continues. A sign-in that completes at once (a linked
/// identity) needs the cookie no more and is not refused.
pub(super) async fn a_callback_decided_after_the_deadline_starts_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let world = world_clocked(
        db,
        UsernamePolicy::ASCII_4_TO_16,
        clock.clone(),
        clock.clone(),
    )
    .await;
    let pending_rows = || {
        scalar::<i64>(
            &world,
            "SELECT COUNT(*) FROM aster_forge_external_auth_pending_flows".to_owned(),
        )
    };
    let deadline = T0 + i64::from(LOGIN_FLOW_SECS);

    // Taken one microsecond before the deadline, decided at it.
    let late = start(&world, PROVIDER).await;
    clock.set(deadline);
    clock.advance_micros(-1);
    let callback = take_callback(&world, &late).await.expect("taken in time");
    clock.advance_micros(1);
    let answer = world
        .flows
        .finish_callback(
            callback,
            &profile("l1", Some("lee@mail.example"), false),
            &"cb",
        )
        .await
        .expect("finish")
        .answer;
    assert!(
        matches!(
            answer,
            ExternalSignIn::Rejected(ExternalRejection::LoginExpired)
        ),
        "decided at the deadline: {answer:?}"
    );
    assert_eq!(pending_rows().await, 0, "rolled back");

    // Decided one microsecond before it, the sign-in continues.
    clock.set(T0);
    let in_time = start(&world, PROVIDER).await;
    clock.set(deadline);
    clock.advance_micros(-1);
    let callback = take_callback(&world, &in_time)
        .await
        .expect("taken in time");
    assert!(matches!(
        world
            .flows
            .finish_callback(
                callback,
                &profile("l1", Some("lee@mail.example"), false),
                &"cb"
            )
            .await
            .expect("finish")
            .answer,
        ExternalSignIn::VerificationRequired { .. }
    ));
    assert_eq!(pending_rows().await, 1);

    // A linked identity decided after the deadline signs in: nothing after it checks the cookie.
    clock.set(T0);
    let vouched = start(&world, PROVIDER).await;
    let callback = take_callback(&world, &vouched).await.expect("taken");
    assert!(matches!(
        world
            .flows
            .finish_callback(
                callback,
                &profile("l2", Some("lin@corp.example"), true),
                &"cb"
            )
            .await
            .expect("finish")
            .answer,
        ExternalSignIn::SignedIn { .. }
    ));
    clock.set(T0);
    let linked = start(&world, PROVIDER).await;
    clock.set(deadline);
    clock.advance_micros(-1);
    let callback = take_callback(&world, &linked).await.expect("taken in time");
    clock.set(deadline + 60);
    assert!(matches!(
        world
            .flows
            .finish_callback(callback, &profile("l2", None, false), &"cb")
            .await
            .expect("finish")
            .answer,
        ExternalSignIn::SignedIn {
            how: SignedInHow::Linked,
            ..
        }
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The creation's own judgement (#708): judged before the deadline, the creation finds the
/// address taken and would leave a pending flow (its owner signs in to link) after the deadline:
/// `LoginExpired`, nothing kept, and the sign-in's cookie cleared.
pub(super) async fn a_creation_past_the_deadline_starts_again(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let world = Arc::new(
        world_clocked(
            db,
            UsernamePolicy::ASCII_4_TO_16,
            clock.clone(),
            clock.clone(),
        )
        .await,
    );
    let deadline = T0 + i64::from(LOGIN_FLOW_SECS);
    let flow = callback(&world, PROVIDER).await;
    let scenario = Scenario::new();
    let judged = scenario.arm("external_auth.create.judged").expect("arm");
    let create = scenario.spawn("create", {
        let world = world.clone();
        let claims = profile("x1", Some("max@mail.example"), true);
        async move { world.flows.finish_callback(flow, &claims, &"create").await }
    });
    let paused = judged.reached().await.expect("judged a creation");
    world
        .db
        .execute_sql("UPDATE aster_forge_auth_accounts SET email = 'max@mail.example' WHERE id = 3")
        .await
        .expect("the address taken");
    clock.set(deadline);
    paused.release();
    let answered = create.join().await.expect("create").expect("an answer");
    assert!(
        matches!(
            answered.answer,
            ExternalSignIn::Rejected(ExternalRejection::LoginExpired)
        ),
        "{:?}",
        answered.answer
    );
    super::mail_step::assert_clears_the_browser(&answered.cookies);
    assert_eq!(
        scalar::<i64>(
            &world,
            "SELECT COUNT(*) FROM aster_forge_external_auth_pending_flows".to_owned(),
        )
        .await,
        0,
        "rolled back"
    );
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}
