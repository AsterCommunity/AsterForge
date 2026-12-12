//! The stack budget of the flows' futures: the flows contract runs in the 2 MiB test stack, and a
//! product's request handler nests these futures in its own. Since #759 the shared lock
//! primitives of `aster_forge_db::lock` build their statements before their futures exist and
//! run them through the connection's own call, so the audit log's and the outbox's row writes
//! take about 1.9 KiB each (6.5 KiB before); the largest awaits are now auth's own reads and
//! writes, which still go through sea-orm's executor futures (#759's second part). Measured in the
//! build the contract runs in (debug, the pinned 1.95.0 toolchain CI runs), each bound is the size
//! reached plus a small margin: growth fails here, loudly. The invitation flows' budgets live
//! beside their own tests (`invitations.rs`), which run as tokio tests of their own.

use aster_forge_auth::accounts::lifecycle::{AdminChange, NameAfterDeletion};
use aster_forge_auth::accounts::{Created, NewAccount};
use aster_forge_auth::flows::{AccessReviewFinish, AccountDeletion, FlowError, NameRelease};
use aster_forge_auth::sessions::{AccessReviewProof, Actor, AdminLock, DeletedAdminLock, Recency};

use super::admin::{LIFETIMES, sessions, sign_in};

use super::*;

/// `administer_in`: 4992 bytes reached on 1.95.0 (7864 before #759).
const ADMINISTER: usize = 5050;
/// `delete_account_in`: 4688 bytes reached on 1.95.0 (7664 before #759).
const DELETE: usize = 4700;
/// `release_deleted_name_in`: 2272 bytes reached on 1.95.0 (6872 before #759).
const RELEASE: usize = 2300;
/// `create_account_in`: 4728 bytes reached on 1.95.0 (7704 before #759).
const CREATE: usize = 4800;
/// `finish_access_review` (#689): 3992 bytes reached on 1.95.0. It runs its own transaction,
/// each attempt boxed (as `change_password`), so this is what a product's handler nests; #759
/// does not change it.
const FINISH_REVIEW: usize = 4000;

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
    // Before the creation: it seeds account 2, which the creation would otherwise take.
    let finish = finish_review_size(&world, &flows).await;
    let (username, email) = (
        UsernamePolicy::ASCII_4_TO_16
            .parse("carol")
            .expect("username"),
        NormalizedEmail::parse("carol@example.com").expect("address"),
    );
    let password = hasher().hash_password("pw").await.expect("hash");
    let create = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let new = NewAccount {
            username: &username,
            email: &email,
            password: &aster_forge_auth::accounts::test_support::new_password_hash(
                password.clone(),
            ),
            must_change_password: false,
        };
        let creation = flows.create_account_in(auth, &Actor::Offline, new, Recency::Any, &"admin");
        let size = std::mem::size_of_val(&creation);
        let Created::Held(_) = creation.await? else {
            panic!("created");
        };
        Ok::<_, FlowError<HookFailed>>(size)
    })
    .await
    .expect("created");
    assert!(
        administer <= ADMINISTER
            && delete <= DELETE
            && release <= RELEASE
            && create <= CREATE
            && finish <= FINISH_REVIEW,
        "administer_in {administer} bytes (budget {ADMINISTER}), delete_account_in {delete} \
         ({DELETE}), release_deleted_name_in {release} ({RELEASE}), create_account_in {create} \
         ({CREATE}), finish_access_review {finish} ({FINISH_REVIEW})"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The size of `finish_access_review`'s future, asked in a full session of a second account (no
/// review due: the size doesn't depend on the answer).
async fn finish_review_size(world: &World, flows: &AccountFlows<Hooks>) -> usize {
    seed(&world.db, 2, "proven", "active").await;
    let sessions = sessions(world).await;
    let (token, _) = sign_in(world, &sessions, 2).await;
    let live = sessions
        .live(&token)
        .await
        .expect("live")
        .expect("a live session");
    let proof = AccessReviewProof::new(&live).expect("a full session");
    let finish = flows.finish_access_review(&sessions, &proof, LIFETIMES, &"finish");
    let size = std::mem::size_of_val(&finish);
    assert!(matches!(
        finish.await.expect("finish"),
        AccessReviewFinish::NothingToDo
    ));
    size
}
