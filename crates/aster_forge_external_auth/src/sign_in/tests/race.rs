//! First callbacks at once (`PostgreSQL`, `MySQL`), each on its own connection: two of one
//! identity create one account, the other answers "sign in to link"; an identity linked while a
//! creation was under way signs in through the link. Never an error.

use std::sync::Arc;

use aster_forge_auth::accounts::AccountLock;
use aster_forge_auth::stage::Identity;
use aster_forge_auth::{AccountId, AuthConnection};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::transaction::with_transaction;
use aster_forge_test::database::TestDatabase;
use aster_forge_validation::identity::username::UsernamePolicy;
use sea_orm::ConnectionTrait as _;

use super::{
    ExternalRejection, ExternalSignIn, SignedInHow, Statement, World, callback, flows_on, links_of,
    migrate_all, profile, scalar, world_on,
};
use crate::sign_in::ExternalFlows;
use crate::store::identities::link::{LinkOutcome, NewIdentity, ProfileSnapshot};
use crate::store::{IdentityNamespace, IdentitySubject};
use crate::testing::{Backend, racing_connections};

/// The external flows of `world`'s product on a connection of their own, and its session.
async fn second_flows(
    database: &TestDatabase,
    world: &World,
) -> (
    ExternalFlows<super::Product>,
    Session,
    sea_orm::DatabaseConnection,
) {
    let connection = racing_connections(database, &world.db, 1)
        .await
        .pop()
        .expect("a connection");
    let session = Session::of(&connection)
        .await
        .expect("the session")
        .expect("a server session");
    let ready = migrate_all(&connection).await;
    let (flows, _passwords) = flows_on(
        &connection,
        &ready,
        &world.product,
        UsernamePolicy::ASCII_4_TO_16,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await;
    (flows, session, connection)
}

/// An account created through the flows: the first-account row is written once, so racing
/// creations below wait on the keys under test, not on that row.
async fn first_account(world: &World) {
    let _created = super::finish(world, &profile("warm", Some("warm@mail.example"), true)).await;
    world.product.0.created.lock().expect("created").clear();
}

/// The first holds its new account, uncommitted, in the profile hook. The second (another
/// username) judges the identity new, creates its account and waits on the first's uncommitted
/// address, which the probe sees; once the first commits, the second finds the address taken,
/// judges again with its owner read under a shared lock, and answers "sign in to link".
pub(super) async fn two_first_callbacks_create_one_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    first_account(&world).await;
    let (flows, session, connection) = second_flows(&database, &world).await;
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *world.product.0.pause.lock().expect("pause") = Some((reached.clone(), release.clone()));
    let claims = profile("race", Some("racer@mail.example"), true);
    let mut other_name = claims.clone();
    other_name.preferred_username = Some("racer".to_owned());
    let first_callback = callback(&world, super::PROVIDER).await;
    let second_callback = callback(&world, super::PROVIDER).await;
    let first = tokio::spawn({
        let world = world.clone();
        async move {
            world
                .flows
                .finish_callback(first_callback, &claims, &"first")
                .await
        }
    });
    reached.notified().await;
    let mut second = tokio::spawn(async move {
        let answer = flows
            .finish_callback(second_callback, &other_name, &"second")
            .await;
        connection.close().await.expect("close");
        answer
    });
    wait_for_lock_waiter(
        &world.db,
        &[session],
        &mut second,
        "the second creation waits on the first's uncommitted address",
    )
    .await;
    release.notify_one();
    let first = first
        .await
        .expect("first")
        .expect("an answer, not an error");
    let second = second
        .await
        .expect("second")
        .expect("an answer, not an error");
    assert!(matches!(
        first,
        ExternalSignIn::SignedIn {
            how: SignedInHow::Created,
            ..
        }
    ));
    assert!(
        matches!(second, ExternalSignIn::SignInToLink { .. }),
        "the second: {second:?}"
    );
    assert_eq!(world.product.0.created.lock().expect("created").len(), 1);
    assert_eq!(links_of(&world, "race").await, 1);
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// The creation holds its new account, its identity not linked yet, when the identity is linked
/// to another account (`user2`); the creation then finds the identity taken, rolls back, and
/// signs in through the link (O53).
pub(super) async fn an_identity_linked_meanwhile_signs_in_through_the_link(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    first_account(&world).await;
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *world.product.0.pause.lock().expect("pause") = Some((reached.clone(), release.clone()));
    let callback = callback(&world, super::PROVIDER).await;
    let claims = profile("twice", Some("fay@mail.example"), true);
    let create = tokio::spawn({
        let (world, claims) = (world.clone(), claims.clone());
        async move {
            world
                .flows
                .finish_callback(callback, &claims, &"create")
                .await
        }
    });
    reached.notified().await;
    let namespace = IdentityNamespace::new(claims.identity_namespace.clone()).expect("namespace");
    let subject = IdentitySubject::new(claims.subject.clone()).expect("subject");
    let other = AccountId::new(2);
    let linked = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AccountLock::Held(held) = world.accounts.lock(auth, other).await? else {
            panic!("user2 is live");
        };
        let held = held.advance::<Identity>();
        world
            .flows
            .stores
            .identities
            .link_in(
                held.auth(),
                NewIdentity {
                    provider: super::PROVIDER,
                    namespace: &namespace,
                    subject: &subject,
                    profile: ProfileSnapshot {
                        email: None,
                        display_name: None,
                    },
                },
            )
            .await
            .map_err(crate::sign_in::ExternalFlowError::<super::Failed>::from)
    })
    .await
    .expect("linked meanwhile");
    assert!(matches!(linked, LinkOutcome::Linked(_)));
    release.notify_one();
    let answer = create
        .await
        .expect("create")
        .expect("an answer, not an error");
    assert!(
        matches!(
            answer,
            ExternalSignIn::SignedIn {
                how: SignedInHow::Linked,
                ..
            }
        ),
        "{answer:?}"
    );
    let linked_to: i64 = scalar(
        &world,
        "SELECT account_id FROM aster_forge_external_auth_identities WHERE subject = 'twice'"
            .to_owned(),
    )
    .await;
    assert_eq!(linked_to, other.get(), "the link made meanwhile stands");
    assert!(
        world
            .accounts
            .find_by_email_in(
                &world.db,
                &aster_forge_validation::email::NormalizedEmail::parse("fay@mail.example")
                    .expect("email"),
            )
            .await
            .expect("find")
            .is_none(),
        "the creation rolled back"
    );
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// A claim judged against a preparation that changes before its transaction (`PostgreSQL`,
/// `MySQL`): the preparation removed, or switched to another external id, by an administrator
/// between the judgement and the claim. The claim's transaction reads it again under the
/// account's lock and claims nothing: "ask your administrator", the account still awaiting.
pub(super) async fn a_preparation_changed_after_the_judgement_claims_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    for (name, change) in [
        (
            "rexr",
            "DELETE FROM aster_forge_external_auth_prepared_sign_ins",
        ),
        (
            "sidr",
            "UPDATE aster_forge_external_auth_prepared_sign_ins SET external_id = 'other'",
        ),
    ] {
        let email = format!("{name}@mail.example");
        let _account = super::prepared::prepare(&world, name, &email, super::prepared::by_id(name))
            .await
            .expect("prepare");
        let flow = callback(&world, super::PROVIDER).await;
        let scenario = Scenario::new();
        let judged = scenario.arm("external_auth.claim.judged").expect("arm");
        let claim = scenario.spawn("claim", {
            let world = world.clone();
            let claims = super::prepared::claiming(name, None, false);
            async move { world.flows.finish_callback(flow, &claims, &"race").await }
        });
        let paused = judged.reached().await.expect("judged a claim");
        world
            .db
            .execute_sql(change)
            .await
            .expect("the administrator");
        paused.release();
        let answer = claim
            .join()
            .await
            .expect("claim")
            .expect("an answer, not an error");
        assert!(
            matches!(
                answer,
                ExternalSignIn::Rejected(ExternalRejection::AskYourAdministrator)
            ),
            "{change}: {answer:?}"
        );
        let standing = world
            .db
            .query_one_raw(Statement::from_string(
                world.db.get_database_backend(),
                format!(
                    "SELECT email_standing FROM aster_forge_auth_accounts WHERE email = '{email}'"
                ),
            ))
            .await
            .expect("query")
            .expect("a row")
            .try_get_by_index::<String>(0)
            .expect("standing");
        assert_eq!(standing, "awaiting_claim", "{change}: nothing claimed");
        world
            .db
            .execute_sql("DELETE FROM aster_forge_external_auth_prepared_sign_ins")
            .await
            .expect("reset");
    }
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// An authoritative-email claim whose account's address an administrator changes between the
/// judgement and the claim (`PostgreSQL`, `MySQL`): the authority vouched for the former address
/// only, so nothing is claimed or proven (m3).
pub(super) async fn an_address_changed_after_the_judgement_claims_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let _mia = super::prepared::prepare(
        &world,
        "miaa",
        "mia@corp.example",
        aster_forge_auth::flows::ClaimMethod::AuthoritativeEmail {
            provider: super::PROVIDER.get(),
        },
    )
    .await
    .expect("prepare");
    let flow = callback(&world, super::PROVIDER).await;
    let scenario = Scenario::new();
    let judged = scenario.arm("external_auth.claim.judged").expect("arm");
    let claim = scenario.spawn("claim", {
        let world = world.clone();
        let claims = profile("m9", Some("mia@corp.example"), true);
        async move { world.flows.finish_callback(flow, &claims, &"race").await }
    });
    let paused = judged.reached().await.expect("judged a claim");
    world
        .db
        .execute_sql(
            "UPDATE aster_forge_auth_accounts SET email = 'mia.new@corp.example' \
             WHERE email = 'mia@corp.example'",
        )
        .await
        .expect("the administrator");
    paused.release();
    let answer = claim.join().await.expect("claim").expect("an answer");
    assert!(
        matches!(
            answer,
            ExternalSignIn::Rejected(ExternalRejection::AskYourAdministrator)
        ),
        "{answer:?}"
    );
    assert_eq!(
        standing_of(&world, "mia.new@corp.example").await,
        "awaiting_claim"
    );
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// O69 across K7's two transactions (`PostgreSQL`, `MySQL`): an administrator prepares an
/// account for a new identity's claim id after its judgement and before its creation. The
/// creation reads the preparations again under the provider's lock and creates nothing: that
/// account is the identity's to claim.
pub(super) async fn a_preparation_after_the_judgement_creates_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let flow = callback(&world, super::PROVIDER).await;
    let scenario = Scenario::new();
    let judged = scenario.arm("external_auth.create.judged").expect("arm");
    let create = scenario.spawn("create", {
        let world = world.clone();
        let claims = super::prepared::claiming("o3", Some("ola@mail.example"), true);
        async move { world.flows.finish_callback(flow, &claims, &"race").await }
    });
    let paused = judged.reached().await.expect("judged a creation");
    let _prepared = super::prepared::prepare(
        &world,
        "olaprep",
        "ola.prepared@mail.example",
        super::prepared::by_id("o3"),
    )
    .await
    .expect("prepare");
    paused.release();
    let answer = create.join().await.expect("create").expect("an answer");
    assert!(
        matches!(
            answer,
            ExternalSignIn::Rejected(ExternalRejection::TryAgain)
        ),
        "{answer:?}"
    );
    assert!(
        world
            .accounts
            .find_by_email_in(
                &world.db,
                &aster_forge_validation::email::NormalizedEmail::parse("ola@mail.example")
                    .expect("email")
            )
            .await
            .expect("find")
            .is_none(),
        "no account created"
    );
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// O69 from the preparation's side (`PostgreSQL`, `MySQL`): the identity is linked after the
/// preparing transaction read (on `MySQL`, its snapshot), before the provider's exclusive lock.
/// The link check reads with a lock, sees the link, and the preparation rolls back.
pub(super) async fn a_link_after_the_snapshot_refuses_the_preparation(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let prepare = tokio::spawn({
        let world = world.clone();
        async move {
            let username =
                aster_forge_validation::identity::username::UsernamePolicy::ASCII_4_TO_16
                    .parse("pia2")
                    .expect("name");
            let email = aster_forge_validation::email::NormalizedEmail::parse("pia@mail.example")
                .expect("email");
            aster_forge_db::transaction::with_transaction(
                &aster_forge_auth::AuthConnection::new(&world.db),
                async |auth| {
                    let backend = world.db.get_database_backend();
                    let _snapshot = auth
                        .transaction()
                        .query_one_raw(Statement::from_string(
                            backend,
                            "SELECT COUNT(*) FROM aster_forge_external_auth_identities".to_owned(),
                        ))
                        .await
                        .map_err(aster_forge_db::DbError::from)?;
                    let _ready = ready_tx.send(());
                    let _go = go_rx.await;
                    world
                        .flows
                        .accounts
                        .create_prepared_in(auth, &username, &email, super::prepared::by_id("o2"))
                        .await
                        .map(|_| ())
                },
            )
            .await
        }
    });
    ready_rx.await.expect("the preparation read");
    let linked = world
        .flows
        .finish_callback(
            callback(&world, super::PROVIDER).await,
            &super::prepared::claiming("o2", Some("pia.own@mail.example"), true),
            &"race",
        )
        .await
        .expect("link");
    assert!(
        matches!(linked, ExternalSignIn::SignedIn { .. }),
        "{linked:?}"
    );
    let _go = go_tx.send(());
    assert!(matches!(
        prepare.await.expect("prepare"),
        Err(aster_forge_auth::flows::FlowError::ClaimUnworkable)
    ));
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

async fn standing_of(world: &super::World, email: &str) -> String {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!("SELECT email_standing FROM aster_forge_auth_accounts WHERE email = '{email}'"),
        ))
        .await
        .expect("query")
        .expect("a row")
        .try_get_by_index::<String>(0)
        .expect("standing")
}

/// O69 with the creation's snapshot fixed early (`PostgreSQL`, `MySQL`): the product's profile
/// hook reads before a reset of another account's sign-in prepares it for the same id, then the
/// creation reads the preparations under the provider's lock. The read locks, so it sees the
/// preparation and creates nothing.
pub(super) async fn a_preparation_after_the_snapshot_creates_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *world.product.0.pause.lock().expect("pause") = Some((reached.clone(), release.clone()));
    let flow = callback(&world, super::PROVIDER).await;
    let create = tokio::spawn({
        let world = world.clone();
        let claims = super::prepared::claiming("o4", Some("oli@mail.example"), true);
        async move { world.flows.finish_callback(flow, &claims, &"race").await }
    });
    reached.notified().await;
    // An existing account prepared by resetting its sign-in: on `MySQL` a new account's insert
    // would wait on the paused creation's own insert.
    let outcome = super::prepared::administer(
        &world,
        aster_forge_auth::AccountId::new(5),
        aster_forge_auth::flows::AdminChange::ResetSignIn(super::prepared::by_id("o4")),
    )
    .await
    .expect("reset the sign-in");
    assert_eq!(outcome, aster_forge_auth::flows::AdminOutcome::Done);
    release.notify_one();
    let answer = create.await.expect("create").expect("an answer");
    assert!(
        matches!(
            answer,
            ExternalSignIn::Rejected(ExternalRejection::TryAgain)
        ),
        "{answer:?}"
    );
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}
