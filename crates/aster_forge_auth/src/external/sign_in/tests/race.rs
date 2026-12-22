//! First callbacks at once (`PostgreSQL`, `MySQL`), each on its own connection: two of one
//! identity create one account, the other answers "sign in to link"; an identity linked while a
//! creation was under way signs in through the link. Never an error.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::sync::Arc;

use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_validation::identity::username::UsernamePolicy;

use crate::accounts::AccountLock;
use crate::sessions::{Recency, SessionLock};
use crate::stage::Identity;
use crate::{AccountId, AuthConnection};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::with_transaction;

use super::{
    ExternalSignIn, SignedInHow, World, callback, flows_on, links_of, migrate_at, profile, scalar,
    world_on,
};
use crate::external::sign_in::ExternalFlows;
use crate::external::store::identities::link::{LinkOutcome, NewIdentity, ProfileSnapshot};
use crate::external::store::{IdentityNamespace, IdentitySubject};
use crate::testing::{Backend, racing_connections};
use aster_forge_external_auth::flow::EmailVerification::Verified;
use aster_forge_test::database::TestDatabase;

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
    let ready = migrate_at(
        &connection,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await;
    let flows = flows_on(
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
    let _created =
        super::finish(world, &profile("warm", Some("warm@mail.example"), Verified)).await;
    world.product.0.created.lock().expect("created").clear();
}

/// The first holds its new account, uncommitted, in the profile hook. The second (another
/// username) judges the identity new, creates its account and waits on the first's uncommitted
/// address, which the probe sees; once the first commits, the second finds the address taken,
/// judges the address again, and answers "sign in to link".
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
    let claims = profile("race", Some("racer@mail.example"), Verified);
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
        .expect("an answer, not an error")
        .answer;
    let second = second
        .await
        .expect("second")
        .expect("an answer, not an error")
        .answer;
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
    let claims = profile("twice", Some("fay@mail.example"), Verified);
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
            .map_err(crate::external::sign_in::ExternalFlowError::<super::Failed>::from)
    })
    .await
    .expect("linked meanwhile");
    assert!(matches!(linked, LinkOutcome::Linked(_)));
    release.notify_one();
    let answer = create
        .await
        .expect("create")
        .expect("an answer, not an error")
        .answer;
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

/// A provider deleted while a first sign-in through it holds its row shared in the transaction
/// that creates the account and links the identity (its second lock of the row, after the
/// judgement's): the deletion (`delete_provider_in`, on its own connection) waits for it, then
/// deletes the row and the identity it linked, so none survives to sign in through a provider
/// created again with the same id. With the identities deleted first, that one would stay on
/// `PostgreSQL` (the mutant's check); `MySQL` deadlocks instead.
pub(super) async fn a_provider_deleted_during_a_sign_in_keeps_no_identity(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    for sql in [
        "CREATE TABLE product_providers (id BIGINT PRIMARY KEY)".to_owned(),
        format!(
            "INSERT INTO product_providers (id) VALUES ({})",
            super::PROVIDER.get()
        ),
    ] {
        world.db.execute_sql(&sql).await.expect("provider row");
    }
    world
        .product
        .0
        .provider_table
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (flows, session, connection) = second_flows(&database, &world).await;
    let proof = super::link::session_of(
        &world,
        &super::account_by(&world, "user4@example.com").await,
        0,
    )
    .await;
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let claims = profile("gone", Some("gone@mail.example"), Verified);
    let first_callback = callback(&world, super::PROVIDER).await;
    // The creation's lock: the judgement locks the row first, then the creation again.
    let creation = world
        .product
        .0
        .provider_locks
        .load(std::sync::atomic::Ordering::SeqCst)
        + 2;
    *world.product.0.provider_pause.lock().expect("pause") =
        Some((creation, (reached.clone(), release.clone())));
    let sign_in = tokio::spawn({
        let world = world.clone();
        async move {
            world
                .flows
                .finish_callback(first_callback, &claims, &"sign-in")
                .await
        }
    });
    reached.notified().await;
    let mut deletion = tokio::spawn(async move {
        let deleted = with_transaction(&AuthConnection::new(&connection), async |auth| {
            let SessionLock::Held(held) = flows
                .accounts
                .account_store()
                .lock_session(auth, &proof, Recency::Any)
                .await?
            else {
                panic!("the session is live");
            };
            flows.delete_provider_in(held, super::PROVIDER).await
        })
        .await;
        connection.close().await.expect("close");
        deleted
    });
    wait_for_lock_waiter(
        &world.db,
        &[session],
        &mut deletion,
        "the deletion waits on the sign-in's shared lock of the provider row",
    )
    .await;
    release.notify_one();
    let signed_in = sign_in
        .await
        .expect("sign-in")
        .expect("an answer, not an error")
        .answer;
    assert!(
        matches!(signed_in, ExternalSignIn::SignedIn { .. }),
        "{signed_in:?}"
    );
    let deleted = deletion
        .await
        .expect("deletion")
        .expect("deleted, not an error");
    assert!(deleted, "the product had the row");
    assert_eq!(
        links_of(&world, "gone").await,
        0,
        "no identity of the deleted provider survives"
    );
    assert_eq!(
        scalar::<i64>(&world, "SELECT COUNT(*) FROM product_providers".to_owned()).await,
        0
    );
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// As [`a_provider_deleted_during_a_sign_in_keeps_no_identity`], but the deletion's transaction
/// does a plain read before `delete_provider_in` (the product's own SQL, or its hook's), while the
/// sign-in still holds the provider row shared and has not linked yet. The sign-in links and
/// commits, and `KeyOrdered`'s key read of the provider's identities still finds the new identity
/// and deletes it: Forge's write transactions read each statement fresh (`READ COMMITTED`, #799),
/// where `MySQL`'s `REPEATABLE READ` answered from the snapshot of that first read.
#[expect(
    clippy::too_many_lines,
    reason = "one deterministic READ COMMITTED race scenario: setup, pause point and assertions share the same world"
)]
pub(super) async fn a_provider_deleted_after_a_plain_read_keeps_no_identity(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    for sql in [
        "CREATE TABLE product_providers (id BIGINT PRIMARY KEY)".to_owned(),
        format!(
            "INSERT INTO product_providers (id) VALUES ({})",
            super::PROVIDER.get()
        ),
    ] {
        world.db.execute_sql(&sql).await.expect("provider row");
    }
    world
        .product
        .0
        .provider_table
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (flows, session, connection) = second_flows(&database, &world).await;
    let proof = super::link::session_of(
        &world,
        &super::account_by(&world, "user4@example.com").await,
        0,
    )
    .await;
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let claims = profile("gone", Some("gone@mail.example"), Verified);
    let first_callback = callback(&world, super::PROVIDER).await;
    // The creation's lock: the judgement locks the row first, then the creation again.
    let creation = world
        .product
        .0
        .provider_locks
        .load(std::sync::atomic::Ordering::SeqCst)
        + 2;
    *world.product.0.provider_pause.lock().expect("pause") =
        Some((creation, (reached.clone(), release.clone())));
    let sign_in = tokio::spawn({
        let world = world.clone();
        async move {
            world
                .flows
                .finish_callback(first_callback, &claims, &"sign-in")
                .await
        }
    });
    reached.notified().await;
    let mut deletion = tokio::spawn(async move {
        let deleted = with_transaction(&AuthConnection::new(&connection), async |auth| {
            // The product's own plain read first, as `delete_provider_row_in` or the product's
            // SQL before the call may do: on `MySQL` it fixes the transaction's snapshot here,
            // before the sign-in links its identity and commits.
            auth.transaction()
                .execute_sql("SELECT COUNT(*) FROM product_providers")
                .await
                .expect("a plain read");
            let SessionLock::Held(held) = flows
                .accounts
                .account_store()
                .lock_session(auth, &proof, Recency::Any)
                .await?
            else {
                panic!("the session is live");
            };
            flows.delete_provider_in(held, super::PROVIDER).await
        })
        .await;
        connection.close().await.expect("close");
        deleted
    });
    wait_for_lock_waiter(
        &world.db,
        &[session],
        &mut deletion,
        "the deletion waits on the sign-in's shared lock of the provider row",
    )
    .await;
    release.notify_one();
    let signed_in = sign_in
        .await
        .expect("sign-in")
        .expect("an answer, not an error")
        .answer;
    assert!(
        matches!(signed_in, ExternalSignIn::SignedIn { .. }),
        "{signed_in:?}"
    );
    let deleted = deletion
        .await
        .expect("deletion")
        .expect("deleted, not an error");
    assert!(deleted, "the product had the row");
    assert_eq!(
        links_of(&world, "gone").await,
        0,
        "no identity of the deleted provider survives"
    );
    assert_eq!(
        scalar::<i64>(&world, "SELECT COUNT(*) FROM product_providers".to_owned()).await,
        0
    );
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}
