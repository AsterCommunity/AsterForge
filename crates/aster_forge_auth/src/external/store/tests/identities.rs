//! The identity table on every backend: the startup contract, link outcomes on the three unique
//! keys, exact (byte-wise) keys and their length limits, the provider fence, the found-identity
//! fence of a sign-in, lock waits and interleavings, pagination, deletes, rollback and D6 error
//! texts.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_api::PageLimit;
use aster_forge_db::ExecuteSql as _;
use std::sync::Arc;

use crate::stage::Identity;
use crate::{AccountId, AuthConnection};
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use chrono::DateTime;
use sea_orm::{ConnectionTrait as _, DatabaseConnection};

use super::super::identities::link::{LinkOutcome, NewIdentity, ProfileSnapshot, SignIn};
use crate::accounts::AccountStore;
use crate::external::store::{
    ExternalAuthField, ExternalAuthStoreError, ExternalIdentity, ExternalIdentityStore, IdentityId,
    IdentityNamespace, IdentitySubject, MAX_IDENTITY_PAGE, ProviderId, Unlink,
};
use crate::testing::{
    Backend, NoProduct, SecondsClock, accounts_of, hold, independent_connections, lock,
    racing_connections, seed_accounts, stores,
};
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::clock::LockAwareClock;
use aster_forge_external_auth::ExternalAuthFieldProblem;

const TABLE: &str = "aster_forge_external_auth_identities";
/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;
const ALICE: AccountId = AccountId::new(7);
const BOB: AccountId = AccountId::new(8);
const CAROL: AccountId = AccountId::new(9);
const GITHUB: ProviderId = ProviderId::new(1);
const MIRROR: ProviderId = ProviderId::new(2);
const ISSUER: &str = "https://accounts.example.com";

type Outcome<T> = Result<T, ExternalAuthStoreError>;

fn ns(value: &str) -> IdentityNamespace {
    IdentityNamespace::new(value).expect("namespace")
}

fn sub(value: &str) -> IdentitySubject {
    IdentitySubject::new(value).expect("subject")
}

fn at(seconds: i64) -> chrono::DateTime<chrono::Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

/// Links in its own auth transaction that locks `account` first.
async fn link(
    db: &DatabaseConnection,
    store: &ExternalIdentityStore,
    account: AccountId,
    provider: ProviderId,
    key: (&str, &str),
    profile: ProfileSnapshot<'_>,
) -> Outcome<LinkOutcome> {
    let accounts = accounts_of(db).await;
    link_with(db, &accounts, store, account, provider, key, profile).await
}

/// [`link`] with an account store made beforehand: for links that race, which must not migrate
/// (to get the store) while another holds the database.
async fn link_with(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    store: &ExternalIdentityStore,
    account: AccountId,
    provider: ProviderId,
    (namespace, subject): (&str, &str),
    profile: ProfileSnapshot<'_>,
) -> Outcome<LinkOutcome> {
    let namespace = IdentityNamespace::new(namespace)?;
    let subject = IdentitySubject::new(subject)?;
    with_transaction(&AuthConnection::new(db), async |auth| {
        let held = hold(accounts, auth, account).await.advance::<Identity>();
        store
            .link_in(
                held.auth(),
                NewIdentity {
                    provider,
                    namespace: &namespace,
                    subject: &subject,
                    profile,
                },
            )
            .await
    })
    .await
}

async fn linked(
    db: &DatabaseConnection,
    store: &ExternalIdentityStore,
    account: AccountId,
    provider: ProviderId,
    key: (&str, &str),
) -> ExternalIdentity {
    match link(
        db,
        store,
        account,
        provider,
        key,
        ProfileSnapshot::default(),
    )
    .await
    .expect("link")
    {
        LinkOutcome::Linked(identity) => identity,
        other => panic!("expected a new link, got {other:?}"),
    }
}

/// Signs in through `found` for `provider` in its own anonymous transaction.
async fn sign_in(
    db: &DatabaseConnection,
    store: &ExternalIdentityStore,
    found: &ExternalIdentity,
    provider: ProviderId,
    profile: ProfileSnapshot<'_>,
) -> Outcome<SignIn> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        let identity = auth.advance::<Identity>();
        store.sign_in_in(&identity, found, provider, profile).await
    })
    .await
}

async fn unlink(
    db: &DatabaseConnection,
    store: &ExternalIdentityStore,
    account: AccountId,
    identity: IdentityId,
) -> Outcome<Unlink> {
    let accounts = accounts_of(db).await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        let held = hold(&accounts, auth, account).await.advance::<Identity>();
        Ok(match store.unlink_row_in(&held, identity).await? {
            Some(_) => Unlink::Unlinked,
            None => Unlink::NotLinked,
        })
    })
    .await
}

async fn row_count(db: &DatabaseConnection) -> i64 {
    db.query_one_raw(sea_orm::Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {TABLE}"),
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index(0)
    .expect("count")
}

async fn find(store: &ExternalIdentityStore, key: (&str, &str)) -> Option<ExternalIdentity> {
    store.find(&ns(key.0), &sub(key.1)).await.expect("find")
}

// --- Startup -------------------------------------------------------------------------------------

/// The set makes the stores ready and a rerun is a no-op; without it the identity store refuses
/// to connect, naming its table.
async fn the_set_makes_the_store_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    let bare = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("no domain");
    let error = ExternalIdentityStore::connect(&bare, ()).expect_err("not verified");
    assert!(error.to_string().contains(TABLE), "{error}");
    stores(&db, SecondsClock::at(T0)).await;
    stores(&db, SecondsClock::at(T0)).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

// --- Link and sign-in ----------------------------------------------------------------------------

/// A link records its time and snapshots; find and the account's list return it; a sign-in
/// through the linking provider records the sign-in time and only the snapshots it carries.
async fn link_and_sign_in_round_trip(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let LinkOutcome::Linked(identity) = link(
        &db,
        &store,
        ALICE,
        GITHUB,
        (ISSUER, "alice-sub"),
        ProfileSnapshot {
            email: Some("alice@example.com"),
            display_name: Some("Alice"),
        },
    )
    .await
    .expect("link") else {
        panic!("a new identity links");
    };
    assert_eq!(identity.account, ALICE);
    assert_eq!(identity.provider, GITHUB);
    assert_eq!(identity.created_at, at(T0));
    assert_eq!(identity.last_login_at, Some(at(T0)));
    assert_eq!(
        find(&store, (ISSUER, "alice-sub")).await,
        Some(identity.clone())
    );
    let page = store
        .list_for_account(ALICE, PageLimit::new(10, u64::MAX), None)
        .await
        .expect("list");
    assert_eq!(page.items, vec![identity.clone()]);
    assert_eq!((page.total, page.next_cursor), (1, None));

    clock.set(T0 + 60);
    let SignIn::Recorded(signed) = sign_in(
        &db,
        &store,
        &identity,
        GITHUB,
        ProfileSnapshot {
            email: Some("alice@new.example.com"),
            display_name: None,
        },
    )
    .await
    .expect("sign in") else {
        panic!("the linked identity signs in");
    };
    assert_eq!(signed.last_login_at, Some(at(T0 + 60)));
    assert_eq!(signed.updated_at, at(T0 + 60));
    assert_eq!(signed.created_at, at(T0));
    assert_eq!(
        signed.email_snapshot.as_deref(),
        Some("alice@new.example.com")
    );
    assert_eq!(
        signed.display_name_snapshot.as_deref(),
        Some("Alice"),
        "kept"
    );
    assert_eq!(find(&store, (ISSUER, "alice-sub")).await, Some(signed));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An identity resolves by its id for its own account only: its own account's read returns the
/// row, another account's or an unknown id returns none, and a deleted id stops resolving.
async fn an_identity_reads_by_its_id_for_its_own_account_only(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let alice = linked(&db, &store, ALICE, GITHUB, (ISSUER, "alice-sub")).await;
    let bob = linked(&db, &store, BOB, GITHUB, (ISSUER, "bob-sub")).await;
    assert_eq!(
        store.find_for_account(ALICE, alice.id).await.expect("find"),
        Some(alice.clone())
    );
    assert_eq!(
        store.find_for_account(BOB, alice.id).await.expect("find"),
        None,
        "another account's identity is not readable by its id"
    );
    assert_eq!(
        store
            .find_for_account(ALICE, IdentityId::new(1_000_000))
            .await
            .expect("find"),
        None,
        "an unknown id resolves to nothing"
    );
    assert_eq!(
        store.find_for_account(ALICE, bob.id).await.expect("find"),
        None,
        "bob's id is not alice's"
    );
    assert_eq!(
        unlink(&db, &store, ALICE, alice.id).await.expect("unlink"),
        Unlink::Unlinked
    );
    assert_eq!(
        store.find_for_account(ALICE, alice.id).await.expect("find"),
        None,
        "a deleted identity stops resolving"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Each unique key decides its outcome, read back from the row that holds it; nothing is written
/// but the first link.
async fn link_outcomes_follow_the_unique_keys(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let first = linked(&db, &store, ALICE, GITHUB, (ISSUER, "s1")).await;
    let none = ProfileSnapshot::default();
    let attempt = |account, provider, key| link(&db, &store, account, provider, key, none);
    assert_eq!(
        attempt(ALICE, GITHUB, (ISSUER, "s1")).await.expect("again"),
        LinkOutcome::AlreadyThisAccount(first.clone())
    );
    assert_eq!(
        attempt(BOB, GITHUB, (ISSUER, "s1")).await.expect("bob"),
        LinkOutcome::IdentityTaken,
        "namespace and subject held by another account"
    );
    assert_eq!(
        attempt(ALICE, MIRROR, (ISSUER, "s1"))
            .await
            .expect("mirror"),
        LinkOutcome::IdentityTaken,
        "the identity is held by this account through another provider"
    );
    assert_eq!(
        attempt(BOB, GITHUB, ("https://other.example.com", "s1"))
            .await
            .expect("provider subject"),
        LinkOutcome::IdentityTaken,
        "the provider's subject is held"
    );
    assert_eq!(
        attempt(ALICE, GITHUB, (ISSUER, "s2")).await.expect("slot"),
        LinkOutcome::ProviderSlotTaken
    );
    assert_eq!(row_count(&db).await, 1);
    assert!(matches!(
        attempt(ALICE, MIRROR, (ISSUER, "s2"))
            .await
            .expect("mirror slot"),
        LinkOutcome::Linked(_)
    ));
    db.close().await.expect("close");
    database.cleanup().await;
}

mod fences;
#[cfg(feature = "database-container-tests")]
use fences::a_sign_in_reads_the_clock_after_the_lock;
use fences::{
    a_link_rolls_back_with_the_transaction, a_sign_in_is_fenced_on_the_found_identity,
    a_sign_in_waits_for_an_unlink, a_waiting_link_reads_the_winner,
    concurrent_links_of_one_identity, the_provider_fence,
};

mod keys;
#[cfg(feature = "database-container-tests")]
mod order;
use keys::{identity_keys_are_exact, key_lengths_are_limited};
#[cfg(feature = "database-container-tests")]
use order::identity_deletes_queue_in_key_order;

mod pages;
use pages::{
    an_oversized_page_is_clamped, database_errors_hide_driver_text, deletes_replace_the_cascades,
    pages_are_stable, the_total_and_the_page_share_one_snapshot,
};

crate::testing::backend_tests! {
    every: [
        the_set_makes_the_store_ready,
        link_and_sign_in_round_trip,
        an_identity_reads_by_its_id_for_its_own_account_only,
        link_outcomes_follow_the_unique_keys,
        identity_keys_are_exact,
        key_lengths_are_limited,
        the_provider_fence,
        a_sign_in_is_fenced_on_the_found_identity,
        a_sign_in_waits_for_an_unlink,
        concurrent_links_of_one_identity,
        a_waiting_link_reads_the_winner,
        a_link_rolls_back_with_the_transaction,
        pages_are_stable,
        an_oversized_page_is_clamped,
        the_total_and_the_page_share_one_snapshot,
        deletes_replace_the_cascades,
        database_errors_hide_driver_text,
    ],
    // The clock read after a lock wait, and the locks a second connection can see.
    servers: [
        a_sign_in_reads_the_clock_after_the_lock,
        identity_deletes_queue_in_key_order,
    ],
}

/// Everything the error prints: its `Debug` and the `Display` of every error in its chain.
fn rendered(error: &(dyn std::error::Error + 'static)) -> String {
    let mut shown = format!("{error:?}");
    let mut next = Some(error);
    while let Some(error) = next {
        shown.push('\n');
        shown.push_str(&error.to_string());
        next = error.source();
    }
    shown
}
