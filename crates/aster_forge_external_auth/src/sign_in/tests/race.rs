//! Two first callbacks of one identity at once (`PostgreSQL`, `MySQL`): one creates the account,
//! the other answers "sign in to link", never an error.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{ExternalSignIn, SignedInHow, callback, profile, world_on};
use crate::testing::Backend;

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
