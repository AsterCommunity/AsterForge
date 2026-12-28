//! The public origin of a mailed link (`SQLite`): the configured one the request names, else the
//! first, fixed at the request; with none configured the request is refused and nothing written.
#![expect(
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::collections::BTreeMap;

use aster_forge_auth::flows::{
    AfterRegistration, EmailChangeRequest, FlowError, NewRegistration, NewStanding, Registration,
};
#[cfg(feature = "invitations")]
use aster_forge_auth::{flows::InvitationIssue, sessions::Actor};
use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};

use super::admin::sessions;
use super::email_change::{pending_of, signed_in};
use super::product_hooks::{ORIGIN, OTHER_ORIGIN, origin_of};
use super::registration::{NotRegistered, PASSWORD, Product, register_as};
use super::worker::profile_locks_reach;
use super::*;
use aster_forge_utils::net::Scheme;

async fn sqlite_world() -> (aster_forge_test::database::TestDatabase, World) {
    let (database, db) = Backend::Sqlite.open().await;
    (database, world(db).await)
}

/// The URLs of the link mails in the outbox, by recipient (deliveries run concurrently, so the
/// outbox's order is not the requests'). A resend supersedes the unsent mail before it, whose
/// payload, URL included, is cleared.
async fn urls(world: &World) -> BTreeMap<String, Vec<String>> {
    let mut urls = BTreeMap::<String, Vec<String>>::new();
    for row in world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT to_address, payload_json FROM aster_forge_mail_outbox ORDER BY id",
        ))
        .await
        .expect("outbox rows")
    {
        let text = |index| row.try_get_by_index::<String>(index).expect("text");
        let payload: serde_json::Value = serde_json::from_str(&text(1)).expect("payload JSON");
        if let Some(url) = payload["url"].as_str() {
            urls.entry(text(0)).or_default().push(url.to_owned());
        }
    }
    urls
}

/// How many rows `table` has.
async fn rows(world: &World, table: &str) -> i64 {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!("SELECT COUNT(*) FROM {table}"),
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("a count")
}

/// Registers `name` with `email` awaiting activation from `request`, then queues its mail.
async fn register_from(
    world: &World,
    flows: &AccountFlows<Hooks>,
    name: &str,
    email: &str,
    request: &RequestOrigin,
) {
    let username = UsernamePolicy::ASCII_4_TO_16.parse(name).expect("username");
    let email = NormalizedEmail::parse(email).expect("address");
    let hash = hasher().hash_password(PASSWORD).await.expect("hash");
    let password = aster_forge_auth::accounts::test_support::new_password_hash(hash);
    let new = NewRegistration {
        username: &username,
        email: &email,
        password: &password,
        standing: NewStanding::AwaitingActivation,
        request,
    };
    let mail = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, FlowError<HookFailed>>(match flows.register_in(auth, new).await? {
            Registration::Created {
                then: AfterRegistration::Activation(mail),
                ..
            } => mail,
            other => panic!("awaiting activation: an activation mail, not {other:?}"),
        })
    })
    .await
    .expect("registered");
    flows
        .queue_registration_mail(mail, "register")
        .expect("queued");
}

/// Issues an invitation to `email` from `request`.
#[cfg(feature = "invitations")]
async fn invite(
    world: &World,
    flows: &AccountFlows<Hooks>,
    email: &str,
    request: &RequestOrigin,
) -> Result<InvitationIssue, FlowError<HookFailed>> {
    let email = NormalizedEmail::parse(email).expect("address");
    with_transaction_effects(
        &AuthConnection::new(&world.db),
        world.wake(),
        async |auth, wake| {
            flows
                .issue_invitation_in(auth, &Actor::Offline, &email, request, &"invite", wake)
                .await
        },
    )
    .await
}

/// Every call that mails a link puts it on the configured origin its request named: a reset,
/// a registration's activation mail, its resend, an email change and its resend, and an
/// invitation (feature `invitations`; the external mail step:
/// `external::sign_in::tests::mail_step`). A request naming
/// no configured origin (a forged `Host`, the other origin over another scheme) gets the first;
/// a default port names the origin without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_link_points_at_the_origin_its_request_named() {
    let (database, world) = sqlite_world().await;
    for id in 1..=4 {
        seed(&world.db, id, "assumed", "active").await;
    }
    seed(&world.db, 5, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 5).await;
    let other = origin_of(Scheme::Https, "other.example.test");
    let (flows, worker) = world.flows();
    let running = start(worker);
    for (id, request) in [
        (1, &other),
        (2, &origin_of(Scheme::Https, "evil.example")),
        (3, &origin_of(Scheme::Http, "other.example.test")),
        (4, &origin_of(Scheme::Https, "other.example.test:443")),
    ] {
        flows
            .request_password_reset(&format!("user{id}@example.com"), request, "request")
            .expect("queued");
    }
    register_from(&world, &flows, "alice", "alice@example.com", &other).await;
    flows
        .request_activation("alice", &other, "request")
        .expect("queued");
    assert_eq!(
        flows
            .request_email_change(&proof, "new5@example.com", &other, &"change")
            .await
            .expect("request"),
        EmailChangeRequest::Sent
    );
    assert_eq!(
        flows
            .resend_email_change(&proof, &other, &"resend")
            .await
            .expect("resend"),
        EmailChangeRequest::Sent
    );
    #[cfg(feature = "invitations")]
    assert!(matches!(
        invite(&world, &flows, "bob@example.com", &other).await,
        Ok(InvitationIssue::Issued(_))
    ));
    running.drain().await;
    let origins: BTreeMap<String, Vec<String>> = urls(&world)
        .await
        .into_iter()
        .map(|(to, urls)| {
            let origins = urls
                .iter()
                .map(|url| url.split_once("/link#").expect("an origin").0.to_owned())
                .collect();
            (to, origins)
        })
        .collect();
    let expected: BTreeMap<String, Vec<String>> = [
        ("alice@example.com", vec![OTHER_ORIGIN]),
        ("new5@example.com", vec![OTHER_ORIGIN]),
        ("user1@example.com", vec![OTHER_ORIGIN]),
        ("user2@example.com", vec![ORIGIN]),
        ("user3@example.com", vec![ORIGIN]),
        ("user4@example.com", vec![OTHER_ORIGIN]),
    ]
    .into_iter()
    // The invitation, with feature `invitations`; without it, no mail to its address.
    .chain(cfg!(feature = "invitations").then_some(("bob@example.com", vec![OTHER_ORIGIN])))
    .map(|(to, origins)| {
        (
            to.to_owned(),
            origins.into_iter().map(str::to_owned).collect(),
        )
    })
    .collect();
    assert_eq!(origins, expected);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The origin is fixed at the request: with both of the worker's slots busy (the first delivery
/// held at the product's profile lock, the second waiting for the writer lock), a third request
/// waits in the queue while the policy's origins are replaced, and its link keeps the origin it
/// was given.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_link_keeps_its_origin_across_a_policy_change() {
    let (database, world) = sqlite_world().await;
    for id in 1..=3 {
        seed(&world.db, id, "assumed", "active").await;
    }
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    for id in [2, 3] {
        flows
            .request_password_reset(&format!("user{id}@example.com"), &REQUEST, "request")
            .expect("queued");
    }
    profile_locks_reach(&world.hooks, 1).await;
    flows
        .request_password_reset("user1@example.com", &REQUEST, "request")
        .expect("queued");
    flows.set_policy(policy_on(
        PasswordSignIn::Enabled,
        format!(r#"["{OTHER_ORIGIN}"]"#).parse().expect("origins"),
    ));
    gate.add_permits(10);
    running.drain().await;
    let urls = urls(&world).await;
    assert_eq!(urls.len(), 3);
    for (to, urls) in urls {
        assert!(
            urls.iter()
                .all(|url| url.starts_with(&format!("{ORIGIN}/link#token="))),
            "{to}: {urls:?}"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A policy with no origin builds (a fresh install, before its setup writes one), and every call
/// that would mail a link is refused before it writes anything: the queued requests, a
/// registration awaiting activation (its address free or taken alike), an invitation (feature
/// `invitations`), and an
/// email change and its resend (no pending address, no allowance slot). An assumed registration
/// mails nothing and goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_origin_refuses_every_link_and_writes_nothing() {
    let (database, world) = sqlite_world().await;
    seed(&world.db, 1, "assumed", "active").await;
    seed(&world.db, 5, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 5).await;
    let (flows, worker) = world.flows_with(policy_on(
        PasswordSignIn::Enabled,
        PublicSiteOrigins::default(),
    ));
    let running = start(worker);
    assert_eq!(
        flows.request_password_reset("user1@example.com", &REQUEST, "request"),
        Err(RequestRefused::NoPublicOrigin)
    );
    assert_eq!(
        flows.request_activation("user1", &REQUEST, "request"),
        Err(RequestRefused::NoPublicOrigin)
    );
    for address in ["alice@example.com", "user1@example.com"] {
        assert!(matches!(
            register_as(&world, &flows, "alice", address, Product::Commits).await,
            Err(NotRegistered::Flow(FlowError::NoPublicOrigin))
        ));
    }
    #[cfg(feature = "invitations")]
    assert!(matches!(
        invite(&world, &flows, "bob@example.com", &REQUEST).await,
        Err(FlowError::NoPublicOrigin)
    ));
    assert!(matches!(
        flows
            .request_email_change(&proof, "new5@example.com", &REQUEST, &"change")
            .await,
        Err(FlowError::NoPublicOrigin)
    ));
    assert!(matches!(
        flows.resend_email_change(&proof, &REQUEST, &"resend").await,
        Err(FlowError::NoPublicOrigin)
    ));
    running.drain().await;
    assert_eq!(pending_of(&world, 5).await, None);
    assert_eq!(rows(&world, "aster_forge_auth_accounts").await, 2);
    for table in [
        "aster_forge_auth_username_holds",
        "aster_forge_auth_invitations",
        "aster_forge_auth_verification_tokens",
        "aster_forge_auth_verification_cooldowns",
        "aster_forge_mail_outbox",
    ] {
        assert_eq!(rows(&world, table).await, 0, "{table}");
    }
    assert!(
        registers_assumed(&world, &flows).await,
        "an assumed registration needs no origin"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Whether an assumed registration created its account, which signs in at once.
async fn registers_assumed(world: &World, flows: &AccountFlows<Hooks>) -> bool {
    let username = UsernamePolicy::ASCII_4_TO_16
        .parse("carol")
        .expect("username");
    let email = NormalizedEmail::parse("carol@example.com").expect("address");
    let hash = hasher().hash_password(PASSWORD).await.expect("hash");
    let password = aster_forge_auth::accounts::test_support::new_password_hash(hash);
    let new = NewRegistration {
        username: &username,
        email: &email,
        password: &password,
        standing: NewStanding::Assumed,
        request: &REQUEST,
    };
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, FlowError<HookFailed>>(matches!(
            flows.register_in(auth, new).await?,
            Registration::Created {
                then: AfterRegistration::SignIn(_),
                ..
            }
        ))
    })
    .await
    .expect("registered")
}
