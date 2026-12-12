//! O27 with feature `external`: an account's deletion removes its external identities, Forge's
//! own credential rows, before the product's `remove_credentials_in` (the test product deletes
//! nothing); another account's identity stays.

use super::*;
use crate::accounts::lifecycle::NameAfterDeletion;
use crate::flows::{AccountDeletion, FlowError};
use crate::sessions::{Actor, AdminLock, Recency};

async fn a_deletion_removes_the_accounts_identities(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let _rita = finish(&world, &profile("r1", Some("rita@mail.example"), Verified)).await;
    let _sam = finish(&world, &profile("s1", Some("sam@mail.example"), Verified)).await;
    let rita = account_by(&world, "rita@mail.example").await;
    assert_eq!(
        (links_of(&world, "r1").await, links_of(&world, "s1").await),
        (1, 1)
    );
    let (accounts, flows) = (world.accounts.clone(), &world.flows.accounts);
    let deleted = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AdminLock::Held(held) = accounts
            .lock_for_admin(auth, &Actor::Offline, rita.id(), Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("rita is live");
        };
        flows
            .delete_account_in(held, NameAfterDeletion::Reserve, &"admin")
            .await
    })
    .await
    .expect("deleted");
    assert!(
        matches!(deleted, AccountDeletion::Deleted(_)),
        "{deleted:?}"
    );
    assert_eq!(links_of(&world, "r1").await, 0, "rita's identity is gone");
    assert_eq!(links_of(&world, "s1").await, 1, "sam's stays");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

pub(super) async fn contract(backend: Backend) {
    Box::pin(a_deletion_removes_the_accounts_identities(backend)).await;
}
