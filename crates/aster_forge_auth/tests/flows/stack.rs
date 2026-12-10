//! The stack budget of the flows' futures: the flows contract runs in the 2 MiB test stack, and a
//! product's request handler nests these futures in its own. Most of each is the audit log's and
//! the outbox's row writes (about 6.5 KiB, outside this crate); the flows add what they keep
//! across their awaits. Measured in the build the contract runs in (debug), each bound is the
//! size reached plus a small margin, at or below what the flow took before the lifecycle
//! (master): growth fails here, loudly.

use aster_forge_auth::accounts::lifecycle::{AdminChange, NameAfterDeletion};
use aster_forge_auth::flows::{AccountDeletion, FlowError, NameRelease};
use aster_forge_auth::sessions::{Actor, AdminLock, DeletedAdminLock, Recency};

use super::*;

/// `administer_in`: 7736 bytes reached (master 7800).
const ADMINISTER: usize = 7800;
/// `delete_account_in`: 7536 bytes reached (master 7976).
const DELETE: usize = 7600;
/// `release_deleted_name_in`: 6744 bytes reached (master 6768).
const RELEASE: usize = 6800;

pub(super) async fn the_flow_futures_fit_the_stack_budget() {
    let (database, db) = Backend::Sqlite.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let accounts = world.accounts.clone();
    let administer = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AdminLock::Held(held) = accounts
            .lock_for_admin(auth, &Actor::Offline, AccountId::new(1), Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("the target is live");
        };
        let changes = [AdminChange::EndSessions];
        let administer = flows.administer_in(held, &changes, &"admin");
        let size = std::mem::size_of_val(&administer);
        let _administered = administer.await?;
        Ok::<_, FlowError<HookFailed>>(size)
    })
    .await
    .expect("administered");
    let delete = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AdminLock::Held(held) = accounts
            .lock_for_admin(auth, &Actor::Offline, AccountId::new(1), Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("the target is live");
        };
        let deletion = flows.delete_account_in(held, NameAfterDeletion::Reserve, &"admin");
        let size = std::mem::size_of_val(&deletion);
        let AccountDeletion::Deleted(_) = deletion.await? else {
            panic!("deleted");
        };
        Ok::<_, FlowError<HookFailed>>(size)
    })
    .await
    .expect("deleted");
    let release = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let DeletedAdminLock::Held(held) = accounts
            .lock_deleted_for_admin(auth, &Actor::Offline, AccountId::new(1), Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("deleted");
        };
        let release = flows.release_deleted_name_in(held, &"admin");
        let size = std::mem::size_of_val(&release);
        let released = release.await?;
        assert_eq!(released, NameRelease::Released);
        Ok::<_, FlowError<HookFailed>>(size)
    })
    .await
    .expect("released");
    assert!(
        administer <= ADMINISTER && delete <= DELETE && release <= RELEASE,
        "administer_in {administer} bytes (budget {ADMINISTER}), delete_account_in {delete} \
         ({DELETE}), release_deleted_name_in {release} ({RELEASE})"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
