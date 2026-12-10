//! Two first callbacks of one identity at once (`PostgreSQL`, `MySQL`): one creates the account,
//! the other answers "sign in to link", never an error.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{ExternalRejection, Statement};
use super::{ExternalSignIn, SignedInHow, callback, profile, world_on};
use crate::testing::Backend;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::testing::interleave::Scenario;
use sea_orm::ConnectionTrait as _;

pub(super) async fn two_first_callbacks_create_one_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *world.product.0.pause.lock().expect("pause") = Some((reached.clone(), release.clone()));
    let claims = profile("race", Some("racer@mail.example"), true);
    let first_callback = callback(&world, super::PROVIDER).await;
    let second_callback = callback(&world, super::PROVIDER).await;
    let first = tokio::spawn({
        let (world, claims) = (world.clone(), claims.clone());
        async move {
            world
                .flows
                .finish_callback(first_callback, &claims, &"first")
                .await
        }
    });
    // The first holds its new account, uncommitted, in the profile hook.
    reached.notified().await;
    let locks = world.product.0.provider_locks.load(Ordering::SeqCst);
    let second = tokio::spawn({
        let (world, claims) = (world.clone(), claims.clone());
        async move {
            world
                .flows
                .finish_callback(second_callback, &claims, &"second")
                .await
        }
    });
    // The second judged the identity new (its provider lock), then creates and waits on the first.
    while world.product.0.provider_locks.load(Ordering::SeqCst) == locks {
        tokio::task::yield_now().await;
    }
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
        let _account =
            super::prepared::prepare(&world, name, &email, &super::prepared::by_id(name))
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
