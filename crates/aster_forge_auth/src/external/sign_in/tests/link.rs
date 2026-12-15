//! The link page (K8): a signed-in account links the identity of a pending sign-in started in the
//! same browser; the email snapshot follows the provider and links nothing.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use crate::sessions::{IssuedSession, SessionProof, SessionTokens, Sessions};
use crate::sign_in::{FirstFactor, PasskeyVerification, SecondFactorInput, SignInLock};
use crate::tokens::{JwtDomain, JwtKey, JwtLeeway, JwtVerifier, TokenLifetime, TokenLifetimes};
use aster_forge_utils::time::ManualClock;

use super::mail_step::{assert_clears_the_browser, browser, mails, pending};
use super::*;
use crate::cookies::CookieHeaders;
use crate::external::sign_in::{LinkCompletion, NotLinked, PendingLink, ReportedAddress};

const KEY: &[u8] = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A session of `account` issued the real way, signed in `ago` seconds before now.
pub(super) async fn session_of(world: &World, account: &Account, ago: i64) -> SessionProof {
    let now = aster_forge_db::clock::Clock::new(Arc::new(SystemClock) as Arc<dyn TimeSource>)
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
        .expect("now");
    session_at(world, account, now - chrono::TimeDelta::seconds(ago)).await
}

/// A session of `account` issued the real way, signed in at `signed_in`.
pub(super) async fn session_at(
    world: &World,
    account: &Account,
    signed_in: chrono::DateTime<chrono::Utc>,
) -> SessionProof {
    let kernel = Kernel::at(world, Arc::new(ManualClock::new(signed_in))).await;
    let factor = FirstFactor::passkey(account, PasskeyVerification::UserVerified);
    let issued = kernel.issue(world, &factor).await;
    let live = kernel
        .sessions
        .live(&issued.into_tokens().access_token)
        .await
        .expect("live read")
        .expect("live");
    SessionProof::new(&live).expect("proof")
}

/// The session kernel over a world's database: what a product signs in and issues sessions with.
pub(super) struct Kernel {
    accounts: AccountStore,
    pub(super) sessions: Sessions,
    no_second: NoSecondFactors,
}

impl Kernel {
    /// The kernel over `world`'s database, reading `clock`.
    pub(super) async fn at(world: &World, clock: Arc<dyn TimeSource>) -> Self {
        let ready = migrate_at(&world.db, clock.clone()).await;
        let tokens = SessionTokens::new(JwtVerifier::new(
            JwtKey::hmac(KEY).expect("key"),
            JwtDomain::new("issuer", "web").expect("domain"),
            JwtLeeway::secs::<0>(),
            clock,
        ))
        .expect("tokens");
        Self {
            accounts: AccountStore::connect(&ready, ()).expect("store"),
            sessions: Sessions::connect(&ready, tokens).await.expect("sessions"),
            no_second: NoSecondFactors::connect(&ready).await.expect("no mfa"),
        }
    }

    /// The session `factor` signs in to, without a second factor, as a product issues it.
    pub(super) async fn issue(&self, world: &World, factor: &FirstFactor) -> IssuedSession {
        let lifetimes = TokenLifetimes {
            access: TokenLifetime::secs::<3600>(),
            refresh: TokenLifetime::secs::<86_400>(),
        };
        with_transaction(&AuthConnection::new(&world.db), async |auth| {
            let SignInLock::Pending(pending) =
                self.accounts.lock_first_factor(auth, factor).await?
            else {
                panic!("the account may sign in");
            };
            let signed_in = self
                .no_second
                .sign_in(pending, SecondFactorInput::None)
                .await?
                .expect("signed in");
            let (_, issued) = self.sessions.issue_in(signed_in, lifetimes).await?;
            Ok::<_, crate::accounts::AccountStoreError>(issued)
        })
        .await
        .expect("issue")
    }
}

/// A sign-in whose provider vouches for `email`, an address an account has: its pending flow.
async fn to_link(world: &World, subject: &str, email: &str) -> PendingLink {
    match finish(world, &profile(subject, Some(email), Verified)).await {
        ExternalSignIn::SignInToLink { link, .. } => link,
        other => panic!("the link page, not {other:?}"),
    }
}

/// The completion's answer, its cookies checked: linked, the committed link consumed the flow and
/// its cookie clears, as for "already linked" (the flow consumed before); "sign in again" and a
/// rolled-back refusal leave the flow live, and its cookie.
async fn complete(world: &World, by: &SessionProof, link: &PendingLink) -> LinkCompletion {
    let answered = world
        .flows
        .complete_link(by, link, browser(), &"link")
        .await
        .expect("complete");
    match answered.answer {
        LinkCompletion::Linked | LinkCompletion::AlreadyLinked => {
            assert_clears_the_browser(&answered.cookies);
        }
        LinkCompletion::SignInAgain
        | LinkCompletion::NotLinked(
            NotLinked::IdentityTaken
            | NotLinked::ProviderSlotTaken
            | NotLinked::ProviderUnavailable
            | NotLinked::DomainNotAllowed,
        ) => assert!(answered.cookies.is_empty(), "{:?}", answered.answer),
        // Clears once the flow is spent (`clearing.rs`), only this browser's cookie.
        LinkCompletion::NotLinked(NotLinked::Expired) if !answered.cookies.is_empty() => {
            assert_clears_the_browser(&answered.cookies);
        }
        LinkCompletion::NotLinked(NotLinked::Expired) => {}
    }
    answered.answer
}

/// A recent session links the identity (a notice mailed), and the repeat answers "already
/// linked"; the identity then signs that account in.
async fn a_recent_session_links(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let owner = account_by(&world, "user4@example.com").await;
    let link = to_link(&world, "k1", "user4@example.com").await;
    let by = session_of(&world, &owner, 0).await;
    let shown = world
        .flows
        .describe_link(&by, &link, browser())
        .await
        .expect("describe")
        .expect("live");
    assert_eq!(
        shown.email,
        ReportedAddress::NoOtherAccount("user4@example.com".to_owned()),
        "its own address"
    );
    assert_eq!(shown.external_account, "alice");
    assert_eq!(complete(&world, &by, &link).await, LinkCompletion::Linked);
    assert_eq!(
        world
            .flows
            .describe_link(&by, &link, browser())
            .await
            .expect("describe"),
        None,
        "the flow is spent"
    );
    let notice = mails(&world).pop().expect("a notice");
    assert_eq!(notice.kind, "sign_in_method_added");
    assert_eq!(notice.to, "user4@example.com");
    assert_eq!(
        complete(&world, &by, &link).await,
        LinkCompletion::AlreadyLinked,
        "G2"
    );
    assert_eq!(mails(&world).len(), 1, "one notice");
    let ExternalSignIn::SignedIn { first_factor, .. } =
        finish(&world, &profile("k1", None, Unverified)).await
    else {
        panic!("linked");
    };
    assert_eq!(first_factor.account(), owner.id());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// What links nothing: an old sign-in, another browser, an off provider, the provider's or the
/// account's address outside the domain list; another account's address is shown.
async fn the_link_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let owner = account_by(&world, "user5@example.com").await;
    let link = to_link(&world, "k2", "user6@example.com").await;
    let old = session_of(&world, &owner, 11 * 60).await;
    assert_eq!(
        complete(&world, &old, &link).await,
        LinkCompletion::SignInAgain
    );
    let by = session_of(&world, &owner, 0).await;
    assert_eq!(
        world
            .flows
            .describe_link(&by, &link, browser())
            .await
            .expect("describe")
            .expect("live")
            .email,
        ReportedAddress::AnotherAccount("user6@example.com".to_owned()),
        "the page says so"
    );
    assert_eq!(
        world
            .flows
            .complete_link(
                &by,
                &link,
                CookieHeaders::new(
                    &["__Host-aster-forge-external-sign-in-0=other"],
                    crate::cookies::tests::https()
                ),
                &"link"
            )
            .await
            .expect("complete")
            .answer,
        LinkCompletion::NotLinked(NotLinked::Expired)
    );
    set_policy(&world, |policy| policy.enabled = false);
    assert_eq!(
        complete(&world, &by, &link).await,
        LinkCompletion::NotLinked(NotLinked::ProviderUnavailable)
    );
    set_policy(&world, |policy| {
        policy.enabled = true;
        policy.allowed_domains = Some(vec!["corp.example".to_owned()]);
    });
    assert_eq!(
        complete(&world, &by, &link).await,
        LinkCompletion::NotLinked(NotLinked::DomainNotAllowed)
    );
    // The provider's address within the list, the account's own outside it (Drive's rule).
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET email = 'owner@corp.example' WHERE id = {}",
            owner.id().get()
        ))
        .await
        .expect("outside the list");
    set_policy(&world, |policy| {
        policy.allowed_domains = Some(vec!["example.com".to_owned()]);
    });
    assert_eq!(
        complete(&world, &by, &link).await,
        LinkCompletion::NotLinked(NotLinked::DomainNotAllowed),
        "the account's own address"
    );
    assert!(mails(&world).is_empty(), "nothing noticed");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The sign-in admission and the flow: a disabled account's or one awaiting activation's session
/// holds nothing, and a declined flow links nothing later.
async fn the_account_and_the_flow_must_allow_it(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let owner = account_by(&world, "user5@example.com").await;
    let link = to_link(&world, "k3", "user6@example.com").await;
    let by = session_of(&world, &owner, 0).await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET status = 'disabled' WHERE id = {}",
            owner.id().get()
        ))
        .await
        .expect("disabled");
    assert_eq!(
        complete(&world, &by, &link).await,
        LinkCompletion::SignInAgain,
        "a disabled account's session holds nothing"
    );
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET status = 'active', \
             email_standing = 'awaiting_activation', email_proven_at = NULL WHERE id = {}",
            owner.id().get()
        ))
        .await
        .expect("awaiting activation");
    assert_eq!(
        complete(&world, &by, &link).await,
        LinkCompletion::SignInAgain,
        "nor an account awaiting activation's"
    );
    let declined = world
        .flows
        .decline_link(&link, browser())
        .await
        .expect("decline");
    assert_clears_the_browser(&declined.cookies);
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET email_standing = 'unchecked' WHERE id = {}",
            owner.id().get()
        ))
        .await
        .expect("active");
    let by = session_of(&world, &owner, 0).await;
    assert_eq!(
        complete(&world, &by, &link).await,
        LinkCompletion::NotLinked(NotLinked::Expired),
        "declined"
    );
    assert!(mails(&world).is_empty(), "nothing noticed");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The snapshot follows the provider (`NULL` when it reports none) and never links: a new
/// identity reporting an address another identity's snapshot shows goes through the mail step.
async fn the_snapshot_follows_and_never_links(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let _created = finish(&world, &profile("s1", Some("ivy@mail.example"), Verified)).await;
    let snapshot = async || {
        world
            .db
            .query_one_raw(Statement::from_string(
                world.db.get_database_backend(),
                "SELECT email_snapshot FROM aster_forge_external_auth_identities \
                 WHERE subject = 's1'"
                    .to_owned(),
            ))
            .await
            .expect("query")
            .expect("a row")
            .try_get_by_index::<Option<String>>(0)
            .expect("snapshot")
    };
    assert_eq!(snapshot().await.as_deref(), Some("ivy@mail.example"));
    let _signed_in = finish(&world, &profile("s1", None, Unverified)).await;
    assert_eq!(snapshot().await, None, "the provider reports none now");
    let _signed_in = finish(&world, &profile("s1", Some("ivy@mail.example"), Unverified)).await;
    let _link = pending(&world, "s2", "ivy@mail.example").await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A linked identity signs in through the provider as one factor, which waits, like any sign-in
/// but the reset's, while the account's access review is due (47, 2026-12-11): refused with its
/// own answer, nothing written; once the review is finished, it signs in.
async fn a_provider_sign_in_waits_for_the_review(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let _created = finish(&world, &profile("r1", Some("rita@mail.example"), Verified)).await;
    let rita = account_by(&world, "rita@mail.example").await;
    let review_due = |due: bool| {
        format!(
            "UPDATE aster_forge_auth_accounts SET access_review_due = {due} WHERE id = {}",
            rita.id()
        )
    };
    world
        .db
        .execute_sql(&review_due(true))
        .await
        .expect("review due");
    let lock = async |factor: FirstFactor| {
        let accounts = world.accounts.clone();
        with_transaction(&AuthConnection::new(&world.db), async |auth| {
            Ok::<_, crate::accounts::AccountStoreError>(
                match accounts.lock_first_factor(auth, &factor).await? {
                    SignInLock::Pending(_) => "pending",
                    SignInLock::Refused => "refused",
                    SignInLock::AccessReviewInProgress => "access_review_in_progress",
                },
            )
        })
        .await
        .expect("lock")
    };
    let ExternalSignIn::SignedIn { first_factor, .. } =
        finish(&world, &profile("r1", None, Unverified)).await
    else {
        panic!("linked");
    };
    let before = footprint(&world, rita.id()).await;
    assert_eq!(lock(first_factor).await, "access_review_in_progress");
    assert_eq!(
        footprint(&world, rita.id()).await,
        before,
        "nothing written: no session, no pending sign-in, no version move, no audit"
    );
    world
        .db
        .execute_sql(&review_due(false))
        .await
        .expect("review finished");
    let ExternalSignIn::SignedIn { first_factor, .. } =
        finish(&world, &profile("r1", None, Unverified)).await
    else {
        panic!("linked");
    };
    assert_eq!(lock(first_factor).await, "pending");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// What a sign-in of `id` could leave: its session version, its sessions, its pending sign-ins,
/// its audit entries.
async fn footprint(world: &World, id: AccountId) -> (i64, i64, i64, i64) {
    let id = id.get();
    (
        scalar(
            world,
            format!("SELECT session_version FROM aster_forge_auth_accounts WHERE id = {id}"),
        )
        .await,
        scalar(
            world,
            format!("SELECT COUNT(*) FROM aster_forge_auth_sessions WHERE account_id = {id}"),
        )
        .await,
        scalar(
            world,
            format!(
                "SELECT COUNT(*) FROM aster_forge_auth_pending_sign_ins WHERE account_id = {id}"
            ),
        )
        .await,
        scalar(
            world,
            format!("SELECT COUNT(*) FROM aster_forge_audit_logs WHERE user_id = {id}"),
        )
        .await,
    )
}

pub(super) async fn contract(backend: Backend) {
    Box::pin(a_recent_session_links(backend)).await;
    Box::pin(a_provider_sign_in_waits_for_the_review(backend)).await;
    Box::pin(the_link_is_refused(backend)).await;
    Box::pin(the_account_and_the_flow_must_allow_it(backend)).await;
    Box::pin(the_snapshot_follows_and_never_links(backend)).await;
}
