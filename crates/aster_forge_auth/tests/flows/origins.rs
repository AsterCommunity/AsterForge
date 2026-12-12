//! The public origin of a mailed link (`SQLite`): the configured one the request names, else the
//! first, fixed at the request; with none configured the request is refused and nothing written.

use aster_forge_auth::flows::{
    AfterRegistration, FlowError, NewRegistration, NewStanding, Registration,
};
use aster_forge_auth::sessions::Actor;
use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};

use super::product_hooks::{ORIGIN, OTHER_ORIGIN};
use super::registration::{NotRegistered, PASSWORD, register_as};
use super::*;

async fn sqlite_world() -> (aster_forge_test::database::TestDatabase, World) {
    let (database, db) = Backend::Sqlite.open().await;
    (database, world(db).await)
}

/// The URLs of the link mails in the outbox, by recipient (deliveries run concurrently, so
/// the outbox's order is not the requests').
async fn urls(world: &World) -> Vec<String> {
    world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT payload_json FROM aster_forge_mail_outbox ORDER BY to_address",
        ))
        .await
        .expect("outbox rows")
        .into_iter()
        .filter_map(|row| {
            let payload: serde_json::Value =
                serde_json::from_str(&row.try_get_by_index::<String>(0).expect("payload"))
                    .expect("payload JSON");
            payload["url"].as_str().map(str::to_owned)
        })
        .collect()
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

/// A reset's link points at the configured origin its request named, else at the first: a `Host`
/// naming no configured origin (or a configured one over another scheme) is never echoed.
pub(super) async fn a_link_points_at_the_origin_its_request_named() {
    let (database, world) = sqlite_world().await;
    for id in 1..=4 {
        seed(&world.db, id, "assumed", "active").await;
    }
    let (flows, worker) = world.flows();
    let running = start(worker);
    for (id, request) in [
        (1, RequestOrigin::new("https", "other.example.test")),
        (2, REQUEST),
        (3, RequestOrigin::new("https", "evil.example")),
        (4, RequestOrigin::new("http", "other.example.test")),
    ] {
        flows
            .request_password_reset(&format!("user{id}@example.com"), request, "request")
            .expect("queued");
    }
    running.drain().await;
    let origins: Vec<String> = urls(&world)
        .await
        .iter()
        .map(|url| url.split("/link#").next().expect("an origin").to_owned())
        .collect();
    assert_eq!(origins, [OTHER_ORIGIN, ORIGIN, ORIGIN, ORIGIN]);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The origin is fixed at the request: a policy swapped in while the request waits (its origins
/// replaced) leaves the queued link on the origin it was given.
pub(super) async fn a_queued_link_keeps_its_origin_across_a_policy_change() {
    let (database, world) = sqlite_world().await;
    seed(&world.db, 1, "assumed", "active").await;
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    flows
        .request_password_reset("user1@example.com", REQUEST, "request")
        .expect("queued");
    flows.set_policy(policy_on(
        PasswordSignIn::Enabled,
        format!(r#"["{OTHER_ORIGIN}"]"#).parse().expect("origins"),
    ));
    gate.add_permits(1);
    running.drain().await;
    assert_eq!(urls(&world).await.len(), 1);
    assert!(urls(&world).await[0].starts_with(&format!("{ORIGIN}/link#token=")));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A policy with no origin builds (a fresh install, before its setup writes one), and every call
/// that would mail a link is refused before it writes anything: the queued requests, a
/// registration awaiting activation (its address free or taken alike) and an invitation. An
/// assumed registration mails nothing and goes on.
pub(super) async fn no_origin_refuses_every_link_and_writes_nothing() {
    let (database, world) = sqlite_world().await;
    seed(&world.db, 1, "assumed", "active").await;
    let (flows, worker) = world.flows_with(policy_on(
        PasswordSignIn::Enabled,
        PublicSiteOrigins::default(),
    ));
    let running = start(worker);
    assert_eq!(
        flows.request_password_reset("user1@example.com", REQUEST, "request"),
        Err(RequestRefused::NoPublicOrigin)
    );
    assert_eq!(
        flows.request_activation("user1", REQUEST, "request"),
        Err(RequestRefused::NoPublicOrigin)
    );
    for address in ["alice@example.com", "user1@example.com"] {
        assert!(matches!(
            register_as(&world, &flows, "alice", address, false).await,
            Err(NotRegistered::Flow(FlowError::NoPublicOrigin))
        ));
    }
    let email = NormalizedEmail::parse("bob@example.com").expect("address");
    let issued = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        flows
            .issue_invitation_in(auth, &Actor::Offline, &email, REQUEST, &"invite")
            .await
    })
    .await;
    assert!(matches!(issued, Err(FlowError::NoPublicOrigin)));
    running.drain().await;
    assert_eq!(rows(&world, "aster_forge_auth_accounts").await, 1);
    assert_eq!(rows(&world, "aster_forge_auth_username_holds").await, 0);
    assert_eq!(rows(&world, "aster_forge_auth_invitations").await, 0);
    assert_eq!(
        rows(&world, "aster_forge_auth_verification_tokens").await,
        0
    );
    assert_eq!(rows(&world, "aster_forge_mail_outbox").await, 0);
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
        request: REQUEST,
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
