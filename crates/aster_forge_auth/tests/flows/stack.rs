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

use super::admin::{LIFETIMES, budget, find_account, mfa, sessions, sign_in};
use aster_forge_auth::accounts::AccountStore;
use aster_forge_auth::sign_in::{
    FirstFactor, NoSecondFactors, PasskeyVerification, SecondFactorInput, SignInLock,
};

use super::*;

/// `administer_in`: 7864 bytes reached on 1.95.0, 7880 with feature `external` (the account's
/// identities deleted with its credentials, #704) (stable 1.100: 7736; master there: 7800).
const ADMINISTER: usize = 7900;
/// `delete_account_in`: 7664 bytes reached on 1.95.0, 7680 with feature `external` (stable
/// 1.100: 7536; master there: 7976).
const DELETE: usize = 7700;
/// `release_deleted_name_in`: 6872 bytes reached on 1.95.0 (stable 1.100: 6744; master there:
/// 6768).
const RELEASE: usize = 6900;
/// `create_account_in`: 7704 bytes reached on 1.95.0, 7720 with feature `external` (#709: 7528;
/// #721 adds the product's
/// `may_administer_in` and a refusal's audit, below `administer_in`, which asks the same hook).
const CREATE: usize = 7800;
/// `finish_access_review` (#689): 3992 bytes reached on 1.95.0 (stable 1.100: 3504; new). It
/// runs its own transaction, each attempt boxed (as `change_password`), so this is what a
/// product's handler nests.
const FINISH_REVIEW: usize = 4000;
/// `MfaStore::second_factor_in` (#704): 4544 bytes reached on 1.95.0. A plain `fn` that moves
/// the pending sign-in to the `Mfa` stage before building its future: as an `async fn` it would
/// keep the sign-in twice.
const SECOND_FACTOR: usize = 4600;
/// `NoSecondFactors::sign_in` (#704): 560 bytes reached on 1.95.0, built as `second_factor_in` is.
const NO_SECOND_FACTORS: usize = 600;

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
    let (second_factor, no_second_factors) = (
        second_factor_size(&world, &flows).await,
        no_second_factors_size().await,
    );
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
            password: &password,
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
            && finish <= FINISH_REVIEW
            && second_factor <= SECOND_FACTOR
            && no_second_factors <= NO_SECOND_FACTORS,
        "administer_in {administer} bytes (budget {ADMINISTER}), delete_account_in {delete} \
         ({DELETE}), release_deleted_name_in {release} ({RELEASE}), create_account_in {create} \
         ({CREATE}), finish_access_review {finish} ({FINISH_REVIEW}), second_factor_in \
         {second_factor} ({SECOND_FACTOR}), NoSecondFactors::sign_in {no_second_factors} \
         ({NO_SECOND_FACTORS})"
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

/// The size of `second_factor_in`'s future for account 2's pending sign-in, as
/// `lock_first_factor` returns it. Measured, not run: the dropped sign-in completes nothing.
async fn second_factor_size(world: &World, flows: &AccountFlows<Hooks>) -> usize {
    let factor = FirstFactor::passkey(
        &find_account(world, 2).await,
        PasskeyVerification::UserVerified,
    );
    let (store, budget) = (mfa(world), budget(world).await);
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("account 2 may sign in");
        };
        let email_codes = flows.email_codes_in(&pending).await.expect("email codes");
        let step = store.second_factor_in(pending, SecondFactorInput::None, &budget, &email_codes);
        Ok::<_, aster_forge_auth::accounts::AccountStoreError>(std::mem::size_of_val(&step))
    })
    .await
    .expect("measured")
}

/// The size of `NoSecondFactors::sign_in`'s future, on a database without the second-factor
/// tables (the only one it connects to). Measured, not run.
async fn no_second_factors_size() -> usize {
    let db = memory_db().await;
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect("migrate");
    seed(&db, 1, "proven", "active").await;
    let accounts = AccountStore::connect(&ready, ()).expect("accounts");
    let steps = NoSecondFactors::connect(&ready)
        .await
        .expect("no second factors");
    let account = accounts
        .find_in(&db, AccountId::new(1))
        .await
        .expect("find")
        .expect("seeded");
    let factor = FirstFactor::passkey(&account, PasskeyVerification::UserVerified);
    let size = with_transaction(&AuthConnection::new(&db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("account 1 may sign in");
        };
        let step = steps.sign_in(pending, SecondFactorInput::None);
        Ok::<_, aster_forge_auth::accounts::AccountStoreError>(std::mem::size_of_val(&step))
    })
    .await
    .expect("measured");
    db.close().await.expect("close");
    size
}
