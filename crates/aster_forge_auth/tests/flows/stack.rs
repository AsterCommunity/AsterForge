//! The stack budget of the flows' futures: the flows contract runs in the 2 MiB test stack, and a
//! product's request handler nests these futures in its own. Most of each is the audit log's and
//! the outbox's row writes (about 6.5 KiB, outside this crate); the flows add what they keep
//! across their awaits. Measured in the build the contract runs in (debug, the pinned 1.95.0
//! toolchain CI runs), each bound is the size reached plus a small margin: growth fails here,
//! loudly. Newer compilers lay these futures out smaller (stable 1.100: 128 bytes less each);
//! measured there, each flow is at or below what it took before the lifecycle (master). The
//! invitation flows' budgets live beside their own tests (`invitations.rs`), which run as tokio
//! tests of their own.

use aster_forge_auth::accounts::lifecycle::{AdminChange, NameAfterDeletion};
use aster_forge_auth::accounts::{Created, NewAccount};
use aster_forge_auth::flows::{AccessReviewFinish, AccountDeletion, FlowError, NameRelease};
use aster_forge_auth::sessions::{AccessReviewProof, Actor, AdminLock, DeletedAdminLock, Recency};

use super::admin::{LIFETIMES, sessions, sign_in};

use super::*;

/// `administer_in`: 7864 bytes reached on 1.95.0 (stable 1.100: 7736; master there: 7800).
const ADMINISTER: usize = 7900;
/// `delete_account_in`: 7664 bytes reached on 1.95.0 (stable 1.100: 7536; master there: 7976).
const DELETE: usize = 7700;
/// `release_deleted_name_in`: 6872 bytes reached on 1.95.0 (stable 1.100: 6744; master there:
/// 6768).
const RELEASE: usize = 6900;
/// `create_account_in`: 7704 bytes reached on 1.95.0 (#709: 7528; #721 adds the product's
/// `may_administer_in` and a refusal's audit, below `administer_in`, which asks the same hook).
const CREATE: usize = 7800;
/// `finish_access_review` (#689): 3992 bytes reached on 1.95.0 (stable 1.100: 3504; new). It
/// runs its own transaction, each attempt boxed (as `change_password`), so this is what a
/// product's handler nests.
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
