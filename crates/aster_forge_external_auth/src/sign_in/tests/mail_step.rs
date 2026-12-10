//! The mail step (K8): an unvouched address confirmed by a mailed link, in the browser that
//! started the sign-in.

use super::*;
use crate::sign_in::{MailStepConfirmation, MailStepRejection, MailStepRequest, PendingLink};

/// The browser that started every sign-in of these tests, with a stray cookie beside it.
pub(super) fn browser() -> BrowserProofs<'static> {
    BrowserProofs::new(&["other", "browser"])
}

/// A sign-in of `subject` reporting the unverified `email`: its pending flow.
pub(super) async fn pending(world: &World, subject: &str, email: &str) -> PendingLink {
    match finish(world, &profile(subject, Some(email), false)).await {
        ExternalSignIn::VerificationRequired { link, .. } => link,
        other => panic!("the mail step, not {other:?}"),
    }
}

/// The mails composed so far.
pub(super) fn mails(world: &World) -> Vec<Sent> {
    world.product.0.mails.lock().expect("mails").clone()
}

async fn ask(world: &World, link: &PendingLink, email: &str) -> MailStepRequest {
    world
        .flows
        .request_email_verification(link, browser(), email, &"ask")
        .await
        .expect("ask")
}

async fn confirm(world: &World, secret: &str, link: &PendingLink) -> MailStepConfirmation {
    world
        .flows
        .confirm_email_verification(secret, link, browser(), &"confirm")
        .await
        .expect("confirm")
}

/// The pending flow's stored creation and expiry, in microseconds.
pub(super) async fn flow_times(world: &World, link: &PendingLink) -> (i64, i64) {
    let row = world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!(
                "SELECT created_at, expires_at FROM aster_forge_external_auth_pending_flows \
                 WHERE flow_hash = '{}'",
                crate::store::flows::FlowHash::of(link.as_str()).as_str()
            ),
        ))
        .await
        .expect("query")
        .expect("a row");
    let read = |index| {
        row.try_get_by_index::<chrono::DateTime<chrono::Utc>>(index)
            .expect("time")
            .timestamp_micros()
    };
    (read(0), read(1))
}

/// A confirmed mail with no account behind it creates the account, proven by its mailbox and
/// without a password, links the identity and signs it in: under either account creation. The
/// ask keeps the flow alive 15 minutes and mails the address, naming the pending sign-in.
async fn a_confirmed_mail_creates_the_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    for (subject, email, creation) in [
        ("m1", "dana@mail.example", AccountCreation::Immediate),
        (
            "m2",
            "erin@mail.example",
            AccountCreation::AfterMailConfirmation,
        ),
    ] {
        set_policy(&world, |policy| policy.account_creation = creation);
        let link = pending(&world, subject, email).await;
        let (created, before) = flow_times(&world, &link).await;
        assert_eq!(ask(&world, &link, email).await, MailStepRequest::Sent);
        let (_, after) = flow_times(&world, &link).await;
        assert!(after > before, "kept 15 minutes from the ask");
        assert!(after - created <= 3_600_000_000, "within the cap");
        let mail = mails(&world).pop().expect("a mail");
        assert_eq!(mail.kind, "external_mail_step");
        assert_eq!(mail.to, email);
        assert_eq!(mail.pending.as_deref(), Some(link.as_str()));
        let secret = mail.link.expect("a link");
        assert!(matches!(
            confirm(&world, &secret, &link).await,
            MailStepConfirmation::SignedIn { .. }
        ));
        let account = account_by(&world, email).await;
        assert!(matches!(account.standing(), EmailStanding::Proven { .. }));
        assert!(!has_password(&world, account.id()).await);
        assert!(
            matches!(
                finish(&world, &profile(subject, None, false)).await,
                ExternalSignIn::SignedIn {
                    how: SignedInHow::Linked,
                    ..
                }
            ),
            "linked"
        );
        assert!(
            matches!(
                confirm(&world, &secret, &link).await,
                MailStepConfirmation::PasteInStartingWindow
            ),
            "the link and the flow are spent"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An address with an account: its owner signs in to link, and the mailbox links nothing; one
/// awaiting a claim: "ask your administrator"; once the flow is declined, nothing.
async fn an_address_with_an_account_signs_in_to_link(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let link = pending(&world, "o1", "user3@example.com").await;
    assert_eq!(
        ask(&world, &link, "user3@example.com").await,
        MailStepRequest::Sent
    );
    let secret = mails(&world)
        .pop()
        .and_then(|mail| mail.link)
        .expect("link");
    assert!(matches!(
        confirm(&world, &secret, &link).await,
        MailStepConfirmation::SignInToLink { .. }
    ));
    assert!(
        matches!(
            finish(&world, &profile("o1", None, false)).await,
            ExternalSignIn::VerificationRequired { .. }
        ),
        "nothing linked"
    );
    world
        .db
        .execute_sql(
            "UPDATE aster_forge_auth_accounts SET email_standing = 'awaiting_claim', \
             email_proven_at = NULL WHERE email = 'user3@example.com'",
        )
        .await
        .expect("awaiting a claim");
    assert_eq!(
        confirm(&world, &secret, &link).await.rejection(),
        Some(MailStepRejection::AskYourAdministrator)
    );
    world
        .flows
        .decline_link(&link, browser())
        .await
        .expect("decline");
    assert!(
        matches!(
            confirm(&world, &secret, &link).await,
            MailStepConfirmation::PasteInStartingWindow
        ),
        "a declined flow answers nothing about the address"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// What the ask refuses and limits: another browser, not an address, outside the domain list, an
/// off provider (each writing nothing); the identity's allowance (429) and, silently, the
/// address's (no mail).
async fn the_ask_is_refused_and_limited(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let link = pending(&world, "r1", "fay@mail.example").await;
    let untouched = flow_times(&world, &link).await;
    assert_eq!(
        world
            .flows
            .request_email_verification(
                &link,
                BrowserProofs::new(&["other"]),
                "fay@mail.example",
                &"ask"
            )
            .await
            .expect("ask"),
        MailStepRequest::StartAgain
    );
    assert_eq!(
        ask(&world, &link, "not an address").await,
        MailStepRequest::InvalidAddress
    );
    set_policy(&world, |policy| {
        policy.allowed_domains = Some(vec!["corp.example".to_owned()]);
    });
    assert_eq!(
        ask(&world, &link, "fay@mail.example").await,
        MailStepRequest::Refused(MailStepRejection::DomainNotAllowed)
    );
    set_policy(&world, |policy| {
        policy.allowed_domains = None;
        policy.enabled = false;
    });
    assert_eq!(
        ask(&world, &link, "fay@mail.example").await,
        MailStepRequest::Refused(MailStepRejection::ProviderUnavailable)
    );
    set_policy(&world, |policy| policy.enabled = true);
    assert!(mails(&world).is_empty(), "nothing mailed");
    assert_eq!(
        flow_times(&world, &link).await,
        untouched,
        "the refused asks kept the flow as it was"
    );
    assert_eq!(
        ask(&world, &link, "fay@mail.example").await,
        MailStepRequest::Sent,
        "and spent no allowance"
    );
    assert!(
        flow_times(&world, &link).await.1 > untouched.1,
        "the mailed answer keeps the flow"
    );
    assert!(matches!(
        ask(&world, &link, "fay@mail.example").await,
        MailStepRequest::Limited { .. }
    ));
    let second = pending(&world, "r2", "fay@mail.example").await;
    let (_, second_before) = flow_times(&world, &second).await;
    assert_eq!(
        ask(&world, &second, "fay@mail.example").await,
        MailStepRequest::Sent,
        "the address's allowance answers the same"
    );
    assert_eq!(mails(&world).len(), 1, "but mails nothing");
    assert!(
        flow_times(&world, &second).await.1 > second_before,
        "the silent answer keeps its flow the same way (N1)"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The confirmation: elsewhere, for another flow, or a declined one, "paste it in the starting
/// window"; registration closed, refused and nothing created.
async fn the_confirmation_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let link = pending(&world, "c1", "gus@mail.example").await;
    let other = pending(&world, "c2", "hal@mail.example").await;
    assert_eq!(
        ask(&world, &link, "gus@mail.example").await,
        MailStepRequest::Sent
    );
    let secret = mails(&world)
        .pop()
        .and_then(|mail| mail.link)
        .expect("link");
    assert!(matches!(
        world
            .flows
            .confirm_email_verification(&secret, &link, BrowserProofs::new(&["other"]), &"c")
            .await
            .expect("confirm"),
        MailStepConfirmation::PasteInStartingWindow
    ));
    assert!(matches!(
        confirm(&world, &secret, &other).await,
        MailStepConfirmation::PasteInStartingWindow
    ));
    set_policy(&world, |policy| policy.registration_open = false);
    let before = flow_times(&world, &link).await;
    assert_eq!(
        confirm(&world, &secret, &link).await.rejection(),
        Some(MailStepRejection::RegistrationClosed)
    );
    assert!(
        world
            .accounts
            .find_by_email_in(
                &world.db,
                &NormalizedEmail::parse("gus@mail.example").expect("email")
            )
            .await
            .expect("find")
            .is_none(),
        "rolled back"
    );
    assert_eq!(
        flow_times(&world, &link).await,
        before,
        "the flow untouched"
    );
    set_policy(&world, |policy| policy.registration_open = true);
    world
        .flows
        .decline_link(&link, browser())
        .await
        .expect("decline");
    assert!(
        matches!(
            confirm(&world, &secret, &link).await,
            MailStepConfirmation::PasteInStartingWindow
        ),
        "a declined flow confirms nothing"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// At the cap the token store may read the clock after the flow's new expiry (its own reading):
/// the link would outlive the flow, so the ask answers "start again", never an error, and writes
/// nothing (N3).
async fn the_ask_at_the_cap_starts_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let now = aster_forge_db::clock::Clock::new(Arc::new(SystemClock) as Arc<dyn TimeSource>)
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
        .expect("now");
    let past_the_flow = now + chrono::TimeDelta::hours(2);
    let world = world_with(
        db,
        UsernamePolicy::ASCII_4_TO_16,
        Arc::new(aster_forge_utils::time::ManualClock::new(past_the_flow)),
    )
    .await;
    let link = pending(&world, "t1", "ida@mail.example").await;
    let before = flow_times(&world, &link).await;
    assert_eq!(
        ask(&world, &link, "ida@mail.example").await,
        MailStepRequest::StartAgain
    );
    assert_eq!(flow_times(&world, &link).await, before, "rolled back");
    assert!(mails(&world).is_empty());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The rejection a confirmation answered, if it was one.
trait Rejection {
    fn rejection(self) -> Option<MailStepRejection>;
}

impl Rejection for MailStepConfirmation {
    fn rejection(self) -> Option<MailStepRejection> {
        match self {
            Self::Rejected(why) => Some(why),
            _ => None,
        }
    }
}

/// The pending flow of a sign-in of `subject` whose driver reported a claim id, with the
/// unverified `email`.
async fn claimed_pending(world: &World, subject: &str, email: &str) -> PendingLink {
    let callback = callback(world, PROVIDER).await;
    let claims = super::prepared::claiming(subject, Some(email), false);
    match world
        .flows
        .finish_callback(callback, &claims, &"callback")
        .await
        .expect("finish")
    {
        ExternalSignIn::VerificationRequired { link, .. } => link,
        other => panic!("the mail step, not {other:?}"),
    }
}

/// O69 after the callback: an administrator prepares an account for the identity's claim id (a
/// reset of another account's sign-in) after the callback, before the confirmation, or, with
/// `paused` (`PostgreSQL`, `MySQL`), while the confirmation's transaction stands before the
/// provider's lock. The confirmation reads the preparations under that lock: "sign in with the
/// provider again" (the next sign-in claims it), nothing created or linked.
pub(super) async fn a_preparation_after_the_callback_stops_the_mail_step(
    backend: Backend,
    paused: bool,
) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let link = claimed_pending(&world, "q1", "quinn@mail.example").await;
    assert_eq!(
        ask(&world, &link, "quinn@mail.example").await,
        MailStepRequest::Sent
    );
    let secret = mails(&world).pop().expect("a mail").link.expect("a link");
    let reset = async || {
        let outcome = super::prepared::administer(
            &world,
            AccountId::new(5),
            AdminChange::ResetSignIn(super::prepared::by_id("q1")),
        )
        .await
        .expect("reset the sign-in");
        assert_eq!(outcome, aster_forge_auth::flows::AdminOutcome::Done);
    };
    let answer = if paused {
        let scenario = aster_forge_db::testing::interleave::Scenario::new();
        let consumed = scenario
            .arm("external_auth.mail_step.consumed")
            .expect("arm");
        let confirming = scenario.spawn("confirm", {
            let (world, link) = (world.clone(), link.clone());
            async move { confirm(&world, &secret, &link).await }
        });
        let paused = consumed
            .reached()
            .await
            .expect("before the provider's lock");
        reset().await;
        paused.release();
        confirming.join().await.expect("confirm")
    } else {
        reset().await;
        confirm(&world, &secret, &link).await
    };
    assert!(
        matches!(
            answer,
            MailStepConfirmation::Rejected(MailStepRejection::SignInWithProviderAgain)
        ),
        "{answer:?}"
    );
    assert!(
        world
            .accounts
            .find_by_email_in(
                &world.db,
                &NormalizedEmail::parse("quinn@mail.example").expect("email")
            )
            .await
            .expect("find")
            .is_none(),
        "nothing created"
    );
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

pub(super) async fn contract(backend: Backend) {
    Box::pin(a_confirmed_mail_creates_the_account(backend)).await;
    Box::pin(an_address_with_an_account_signs_in_to_link(backend)).await;
    Box::pin(the_ask_is_refused_and_limited(backend)).await;
    Box::pin(the_confirmation_is_refused(backend)).await;
    Box::pin(the_ask_at_the_cap_starts_again(backend)).await;
    Box::pin(a_preparation_after_the_callback_stops_the_mail_step(
        backend, false,
    ))
    .await;
}
