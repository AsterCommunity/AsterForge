//! The mail step (K8): an unvouched address confirmed by a mailed link, in the browser that
//! started the sign-in.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;
use crate::cookies::{CookieHeaders, CookieIntent};
use crate::external::sign_in::{
    ExternalFlowError, MailStepConfirmation, MailStepRejection, MailStepRequest, PendingLink,
};
use crate::flows::FlowError;

/// The `Cookie` header of the browser that started every sign-in of these tests (its cookie
/// `browser`), with a stray cookie before it.
const BROWSER: &str =
    "__Host-aster-forge-external-sign-in-0=other; __Host-aster-forge-external-sign-in-1=browser";
/// Another browser's `Cookie` header.
const OTHER_BROWSER: &str = "__Host-aster-forge-external-sign-in-0=other";

/// The browser that started every sign-in of these tests, with a stray cookie beside it.
pub(super) fn browser() -> CookieHeaders<'static> {
    CookieHeaders::new(&[BROWSER], crate::cookies::tests::https())
}

/// Asserts `cookies` only clear the cookie [`browser`] started the sign-in with.
pub(super) fn assert_clears_the_browser(cookies: &[CookieIntent]) {
    let rendered: Vec<_> = cookies
        .iter()
        .map(|intent| {
            crate::cookies::tests::https()
                .render(intent)
                .as_str()
                .to_owned()
        })
        .collect();
    assert_eq!(
        rendered,
        [
            "__Host-aster-forge-external-sign-in-1=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax; Secure"
        ]
    );
}

/// A sign-in of `subject` reporting the unverified `email`: its pending flow.
pub(super) async fn pending(world: &World, subject: &str, email: &str) -> PendingLink {
    match finish(world, &profile(subject, Some(email), Unverified)).await {
        ExternalSignIn::VerificationRequired { link, .. } => link,
        other => panic!("the mail step, not {other:?}"),
    }
}

/// The mails composed so far.
pub(super) fn mails(world: &World) -> Vec<Sent> {
    world.product.0.mails.lock().expect("mails").clone()
}

/// The ask's answer, its cookies checked: only "start again" may clear (once the flow is spent,
/// `clearing.rs`), and only this browser's cookie.
async fn ask(world: &World, link: &PendingLink, email: &str) -> MailStepRequest {
    let answered = world
        .flows
        .request_email_verification(link, browser(), email, &REQUEST, &"ask")
        .await
        .expect("ask");
    match answered.answer {
        MailStepRequest::StartAgain if !answered.cookies.is_empty() => {
            assert_clears_the_browser(&answered.cookies);
        }
        _ => assert!(answered.cookies.is_empty(), "{:?}", answered.answer),
    }
    answered.answer
}

/// The confirmation's answer, its cookies checked: signed in, the committed confirmation
/// consumed the flow and its cookie clears; "sign in to link" keeps the flow live, and its cookie.
async fn confirm(world: &World, secret: &str, link: &PendingLink) -> MailStepConfirmation {
    let answered = world
        .flows
        .confirm_email_verification(secret, link, browser(), &"confirm")
        .await
        .expect("confirm");
    match answered.answer {
        MailStepConfirmation::SignedIn { .. } => assert_clears_the_browser(&answered.cookies),
        // "Sign in to link" goes on to the link page; a refusal rolls back. The flow runs either
        // way, and its cookie stays.
        MailStepConfirmation::SignInToLink { .. } | MailStepConfirmation::Rejected(_) => {
            assert!(answered.cookies.is_empty(), "{:?}", answered.answer);
        }
        // Clears once the flow is spent (`clearing.rs`), only this browser's cookie.
        MailStepConfirmation::PasteInStartingWindow if !answered.cookies.is_empty() => {
            assert_clears_the_browser(&answered.cookies);
        }
        MailStepConfirmation::PasteInStartingWindow => {}
    }
    answered.answer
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
                crate::external::store::flows::FlowHash::of(link.as_str()).as_str()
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
pub(super) async fn a_confirmed_mail_creates_the_account(backend: Backend) {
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
                finish(&world, &profile(subject, None, Unverified)).await,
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

/// An address with an account: its owner signs in to link, and the mailbox links nothing; once
/// the flow is declined, nothing.
pub(super) async fn an_address_with_an_account_signs_in_to_link(backend: Backend) {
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
            finish(&world, &profile("o1", None, Unverified)).await,
            ExternalSignIn::VerificationRequired { .. }
        ),
        "nothing linked"
    );
    let declined = world
        .flows
        .decline_link(&link, browser())
        .await
        .expect("decline");
    assert_clears_the_browser(&declined.cookies);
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
pub(super) async fn the_ask_is_refused_and_limited(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let link = pending(&world, "r1", "fay@mail.example").await;
    let untouched = flow_times(&world, &link).await;
    assert_eq!(
        world
            .flows
            .request_email_verification(
                &link,
                CookieHeaders::new(&[OTHER_BROWSER], crate::cookies::tests::https()),
                "fay@mail.example",
                &REQUEST,
                &"ask"
            )
            .await
            .expect("ask")
            .answer,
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
pub(super) async fn the_confirmation_is_refused(backend: Backend) {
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
            .confirm_email_verification(
                &secret,
                &link,
                CookieHeaders::new(&[OTHER_BROWSER], crate::cookies::tests::https()),
                &"c"
            )
            .await
            .expect("confirm")
            .answer,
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
    let declined = world
        .flows
        .decline_link(&link, browser())
        .await
        .expect("decline");
    assert_clears_the_browser(&declined.cookies);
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

/// The provider as the confirmation locks it decides, not as it was when the link was mailed:
/// deleted, disabled, or no longer taking the address's domain, it refuses, and the whole
/// transaction rolls back. No account, no linked identity, and the flow and the link stay unspent:
/// once the provider takes the account again, the same link confirms.
pub(super) async fn the_confirmation_asks_the_provider_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let link = pending(&world, "p1", "jan@mail.example").await;
    assert_eq!(
        ask(&world, &link, "jan@mail.example").await,
        MailStepRequest::Sent
    );
    let mailed = mails(&world)
        .pop()
        .and_then(|mail| mail.link)
        .expect("link");
    let accounts = || {
        scalar::<i64>(
            &world,
            "SELECT COUNT(*) FROM aster_forge_auth_accounts".to_owned(),
        )
    };
    let (accounts_before, flow_before) = (accounts().await, flow_times(&world, &link).await);
    let disabled = ProviderPolicy {
        enabled: false,
        ..open_policy()
    };
    let another_domain = ProviderPolicy {
        allowed_domains: Some(vec!["corp.example".to_owned()]),
        ..open_policy()
    };
    for (case, provider, refusal) in [
        ("deleted", None, MailStepRejection::ProviderUnavailable),
        (
            "disabled",
            Some(disabled),
            MailStepRejection::ProviderUnavailable,
        ),
        (
            "another domain",
            Some(another_domain),
            MailStepRejection::DomainNotAllowed,
        ),
    ] {
        *world.product.0.policy.lock().expect("policy") = provider;
        // Not through `confirm`, which looks at the cookies first: the rollback is the point here.
        let refused = world
            .flows
            .confirm_email_verification(&mailed, &link, browser(), &"confirm")
            .await
            .expect("confirm");
        assert_eq!(refused.answer.rejection(), Some(refusal), "{case}");
        assert_eq!(accounts().await, accounts_before, "{case}: no account");
        assert_eq!(links_of(&world, "p1").await, 0, "{case}: no identity");
        assert_eq!(
            flow_times(&world, &link).await,
            flow_before,
            "{case}: the flow untouched"
        );
        assert!(refused.cookies.is_empty(), "{case}: its cookie stays");
    }
    *world.product.0.policy.lock().expect("policy") = Some(open_policy());
    assert!(
        matches!(
            confirm(&world, &mailed, &link).await,
            MailStepConfirmation::SignedIn { .. }
        ),
        "neither the flow nor the link was spent"
    );
    assert_eq!(accounts().await, accounts_before + 1);
    assert_eq!(links_of(&world, "p1").await, 1);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// At the cap the token store may read the clock after the flow's new expiry (its own reading):
/// the link would outlive the flow, so the ask answers "start again", never an error, and writes
/// nothing (N3).
pub(super) async fn the_ask_at_the_cap_starts_again(backend: Backend) {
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

/// The ask's link is on the configured origin the request named; with no public origin
/// configured the ask is refused before it reads anything: the flow is not kept alive, and no
/// link, allowance slot or mail is written.
pub(super) async fn the_ask_links_on_the_requests_origin_or_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let link = pending(&world, "o1", "fay@mail.example").await;
    world.flows.accounts.set_policy(flow_policy(
        UsernamePolicy::ASCII_4_TO_16,
        r#"["https://accounts.example.test", "https://other.example.test"]"#,
    ));
    let other = TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 9)),
        aster_forge_utils::net::OriginFields {
            scheme: aster_forge_utils::net::Scheme::Https,
            host: Some("other.example.test"),
            forwarded_proto: None,
            forwarded_host: None,
        },
    );
    assert_eq!(
        world
            .flows
            .request_email_verification(&link, browser(), "fay@mail.example", &other, &"ask")
            .await
            .expect("ask")
            .answer,
        MailStepRequest::Sent
    );
    assert_eq!(
        mails(&world)[0].origin.as_deref(),
        Some("https://other.example.test")
    );
    let counts = async || {
        let mut counts = Vec::new();
        for table in [
            "aster_forge_auth_verification_tokens",
            "aster_forge_auth_verification_cooldowns",
            "aster_forge_mail_outbox",
        ] {
            counts.push(scalar::<i64>(&world, format!("SELECT COUNT(*) FROM {table}")).await);
        }
        counts
    };
    let (before, untouched) = (counts().await, flow_times(&world, &link).await);
    world
        .flows
        .accounts
        .set_policy(flow_policy(UsernamePolicy::ASCII_4_TO_16, "[]"));
    assert!(matches!(
        world
            .flows
            .request_email_verification(&link, browser(), "fay@mail.example", &REQUEST, &"ask")
            .await,
        Err(ExternalFlowError::Flow(FlowError::NoPublicOrigin))
    ));
    assert_eq!(flow_times(&world, &link).await, untouched);
    assert_eq!(counts().await, before);
    assert_eq!(mails(&world).len(), 1);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The ask refuses while registration is closed or mail is unavailable, before mailing anything
/// and writing nothing: the flow keeps its times, no allowance is spent, and the same ask works
/// once the policy allows it.
pub(super) async fn the_ask_refuses_without_mail_or_registration(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let link = pending(&world, "r1", "quinn@mail.example").await;
    let untouched = flow_times(&world, &link).await;
    set_policy(&world, |policy| {
        policy.mail = MailAvailability::Unavailable;
    });
    assert_eq!(
        ask(&world, &link, "quinn@mail.example").await,
        MailStepRequest::Refused(MailStepRejection::MailUnavailable)
    );
    assert!(mails(&world).is_empty(), "nothing mailed");
    assert_eq!(
        flow_times(&world, &link).await,
        untouched,
        "rolled back: the flow untouched"
    );
    set_policy(&world, |policy| {
        policy.mail = MailAvailability::Available;
        policy.registration_open = false;
    });
    assert_eq!(
        ask(&world, &link, "quinn@mail.example").await,
        MailStepRequest::Refused(MailStepRejection::RegistrationClosed)
    );
    assert!(mails(&world).is_empty(), "nothing mailed");
    assert_eq!(
        flow_times(&world, &link).await,
        untouched,
        "rolled back: the flow untouched"
    );
    set_policy(&world, |policy| policy.registration_open = true);
    assert_eq!(
        ask(&world, &link, "quinn@mail.example").await,
        MailStepRequest::Sent
    );
    assert_eq!(
        mails(&world).len(),
        1,
        "no allowance was spent by the refusals"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
