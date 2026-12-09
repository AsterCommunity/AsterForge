//! The identity table on every backend: the startup contract, link outcomes on the three unique
//! keys, exact (byte-wise) keys and their length limits, the provider fence, the found-identity
//! fence of a sign-in, lock waits and interleavings, pagination, deletes, rollback and D6 error
//! texts.

use aster_forge_db::ExecuteSql as _;
use std::num::NonZeroU32;
use std::sync::Arc;

use aster_forge_auth::stage::{Identity, NoAccount};
use aster_forge_auth::{AccountId, AuthConnection, AuthTxn};
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use chrono::DateTime;
use sea_orm::{ConnectionTrait as _, DatabaseConnection};

use super::super::identities::link::{LinkOutcome, NewIdentity, ProfileSnapshot, SignIn};
use crate::testing::{
    Backend, NoProduct, SecondsClock, accounts_of, hold, lock, racing_connections, seed_accounts,
    stores,
};
use crate::{
    ExternalAuthFieldProblem,
    store::{
        ExternalAuthField, ExternalAuthStoreError, ExternalIdentity, ExternalIdentityStore,
        IdentityId, IdentityNamespace, IdentitySubject, MAX_IDENTITY_PAGE, ProviderId,
    },
};
use aster_forge_auth::accounts::AccountStore;
use aster_forge_db::clock::LockAwareClock;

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
) -> Outcome<bool> {
    let accounts = accounts_of(db).await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        let held = hold(&accounts, auth, account).await.advance::<Identity>();
        store.unlink_in(held.auth(), identity).await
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
    let error = ExternalIdentityStore::connect(&bare).expect_err("not verified");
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
        .list_for_account(ALICE, None, NonZeroU32::new(10).expect("limit"))
        .await
        .expect("list");
    assert_eq!(page.items, vec![identity.clone()]);
    assert_eq!(page.next, None);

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

/// Keys compare byte for byte on every backend: case and a trailing space make distinct
/// identities (`MySQL`'s default collation would merge them).
async fn identity_keys_are_exact(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let upper = linked(&db, &store, ALICE, GITHUB, (ISSUER, "AbC")).await;
    let lower = linked(&db, &store, BOB, GITHUB, (ISSUER, "abc")).await;
    let spaced = linked(&db, &store, CAROL, GITHUB, (ISSUER, "abc ")).await;
    let other_issuer = linked(
        &db,
        &store,
        ALICE,
        MIRROR,
        ("https://ACCOUNTS.example.com", "abc"),
    )
    .await;
    assert_eq!(find(&store, (ISSUER, "AbC")).await, Some(upper));
    assert_eq!(find(&store, (ISSUER, "abc")).await, Some(lower));
    assert_eq!(find(&store, (ISSUER, "abc ")).await, Some(spaced));
    assert_eq!(
        find(&store, ("https://ACCOUNTS.example.com", "abc")).await,
        Some(other_issuer)
    );
    assert_eq!(find(&store, (ISSUER, "ABC")).await, None);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The namespace holds 512 bytes and the subject 255 on every backend (the longest key fits
/// `MySQL`'s index); one byte more, an empty value or a control character is refused before any
/// write.
async fn key_lengths_are_limited(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    // Multi-byte characters: the limit is in bytes, which every backend's column holds.
    let namespace_512 = format!("https://{}", "é".repeat(252));
    assert_eq!(namespace_512.len(), 512);
    let subject_255 = format!("{}x", "é".repeat(127));
    assert_eq!(subject_255.len(), 255);
    for (account, provider, namespace, subject) in [
        (
            AccountId::new(1),
            ProviderId::new(11),
            &"n".repeat(511),
            "s",
        ),
        (AccountId::new(2), ProviderId::new(12), &namespace_512, "s"),
        (
            AccountId::new(3),
            ProviderId::new(13),
            &namespace_512,
            &"s".repeat(254),
        ),
        (
            AccountId::new(4),
            ProviderId::new(14),
            &namespace_512,
            subject_255.as_str(),
        ),
    ] {
        let identity = linked(&db, &store, account, provider, (namespace, subject)).await;
        assert_eq!(find(&store, (namespace, subject)).await, Some(identity));
    }
    let too_long = |field, max_bytes| ExternalAuthStoreError::InvalidEntry {
        field,
        problem: ExternalAuthFieldProblem::TooLong { max_bytes },
    };
    for (namespace, subject, expected) in [
        (
            "n".repeat(513),
            "s".to_owned(),
            too_long(ExternalAuthField::IdentityNamespace, 512),
        ),
        (
            "n".to_owned(),
            "s".repeat(256),
            too_long(ExternalAuthField::IdentitySubject, 255),
        ),
    ] {
        let error = link(
            &db,
            &store,
            ALICE,
            GITHUB,
            (&namespace, &subject),
            ProfileSnapshot::default(),
        )
        .await
        .expect_err("too long");
        assert_eq!(error.to_string(), expected.to_string());
    }
    for (field, value) in [
        (ExternalAuthField::IdentityNamespace, ""),
        (ExternalAuthField::IdentityNamespace, "issuer\0"),
        (ExternalAuthField::IdentitySubject, "sub\n"),
    ] {
        let error = if field == ExternalAuthField::IdentityNamespace {
            IdentityNamespace::new(value).expect_err("refused")
        } else {
            IdentitySubject::new(value).expect_err("refused")
        };
        assert!(
            matches!(error, ExternalAuthStoreError::InvalidEntry { field: refused, .. } if refused == field),
            "{error}"
        );
    }
    let error = link(
        &db,
        &store,
        ALICE,
        GITHUB,
        (ISSUER, "s"),
        ProfileSnapshot {
            email: Some(&"e".repeat(256)),
            display_name: None,
        },
    )
    .await
    .expect_err("snapshot too long");
    assert_eq!(
        error.to_string(),
        too_long(ExternalAuthField::Email, 255).to_string()
    );
    assert_eq!(row_count(&db).await, 4, "refused links wrote nothing");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The provider fence: an identity signs in only through the provider it was linked through; a
/// second provider with the same namespace gets `ProviderMismatch` and writes nothing.
async fn the_provider_fence(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let identity = linked(&db, &store, ALICE, GITHUB, (ISSUER, "alice")).await;
    clock.set(T0 + 5);
    assert_eq!(
        sign_in(&db, &store, &identity, MIRROR, ProfileSnapshot::default())
            .await
            .expect("sign in"),
        SignIn::ProviderMismatch
    );
    assert_eq!(find(&store, (ISSUER, "alice")).await, Some(identity));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A sign-in is fenced on the identity it found: after an unlink it is `NotLinked`, and so it is
/// after an unlink and a link of the same key to another account; an account cannot unlink
/// another account's identity.
async fn a_sign_in_is_fenced_on_the_found_identity(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let none = ProfileSnapshot::default();
    let found = linked(&db, &store, ALICE, GITHUB, (ISSUER, "alice")).await;
    assert!(!unlink(&db, &store, BOB, found.id).await.expect("bob"));
    assert!(unlink(&db, &store, ALICE, found.id).await.expect("unlink"));
    assert!(!unlink(&db, &store, ALICE, found.id).await.expect("again"));
    assert_eq!(
        sign_in(&db, &store, &found, GITHUB, none)
            .await
            .expect("sign in"),
        SignIn::NotLinked
    );
    let relinked = linked(&db, &store, BOB, GITHUB, (ISSUER, "alice")).await;
    assert_eq!(
        sign_in(&db, &store, &found, GITHUB, none)
            .await
            .expect("stale"),
        SignIn::NotLinked,
        "the key now belongs to another link"
    );
    assert!(matches!(
        sign_in(&db, &store, &relinked, GITHUB, none)
            .await
            .expect("current"),
        SignIn::Recorded(_)
    ));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A sign-in waiting on an unlink that holds the row: once the unlink commits, the sign-in finds
/// nothing (`NotLinked`), on every backend. The unlink pauses after its delete with the row lock
/// held; on `PostgreSQL` and `MySQL` the sign-in is seen waiting for that lock.
async fn a_sign_in_waits_for_an_unlink(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let found = linked(&db, &store, ALICE, GITHUB, (ISSUER, "a")).await;
    let mut connections = racing_connections(&database, &db, 2).await;
    let (signer, unlinker) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let scenario = Scenario::new();
    let deleted = scenario
        .arm("external_auth_identities.unlink.deleted")
        .expect("arm");
    let unlinking = scenario.spawn("unlink", {
        let store = store.clone();
        async move { unlink(&unlinker, &store, ALICE, found.id).await }
    });
    let paused = deleted.reached().await.expect("unlink holds the row");
    let session = Session::of(&signer).await.unwrap();
    let mut signing = tokio::spawn({
        let (store, found) = (store.clone(), found.clone());
        async move { sign_in(&signer, &store, &found, GITHUB, ProfileSnapshot::default()).await }
    });
    // `SQLite` has no session to observe (its racing connections share the writer pool).
    if let Some(session) = session {
        wait_for_lock_waiter(&db, &[session], &mut signing, "sign-in waits").await;
    }
    paused.release();
    assert!(unlinking.join().await.expect("join").expect("unlink"));
    assert_eq!(
        signing.await.expect("task").expect("sign in"),
        SignIn::NotLinked
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D1 (`PostgreSQL` and `MySQL`): a sign-in that waited for the identity's row lock records the
/// time after the wait. Another transaction holds the row; the clock reads `T0 + 1` while it is
/// held and `T0 + 9` after.
async fn a_sign_in_reads_the_clock_after_the_lock(backend: Backend) {
    let (database, db) = backend.open().await;
    let (store, _) = stores(&db, SecondsClock::at(T0)).await;
    let found = linked(&db, &store, ALICE, GITHUB, (ISSUER, "a")).await;
    // The waiter's store, built before anything holds a lock.
    let clock = Arc::new(LockAwareClock::new(T0 + 1, T0 + 9));
    let (waiting, _) = stores(&db, clock.clone()).await;
    let mut connections = racing_connections(&database, &db, 2).await;
    let (waiter, holder) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let holding = aster_forge_db::transaction::begin(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE",
            found.id
        ))
        .await
        .expect("hold the row");
    let session = Session::of(&waiter).await.unwrap().expect("not SQLite");
    let mut signing = tokio::spawn({
        let (store, found) = (waiting, found.clone());
        async move { sign_in(&waiter, &store, &found, GITHUB, ProfileSnapshot::default()).await }
    });
    wait_for_lock_waiter(&db, &[session], &mut signing, "sign-in waits").await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let SignIn::Recorded(signed) = signing.await.expect("task").expect("sign in") else {
        panic!("signs in");
    };
    assert_eq!(signed.last_login_at, Some(at(T0 + 9)));
    assert_eq!(clock.reads_while_held(), 0, "no clock read before the lock");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Eight accounts link one identity at once: exactly one `Linked`, every other
/// `IdentityTaken`, one row.
async fn concurrent_links_of_one_identity(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    seed_accounts(&db, 100..=107).await.expect("accounts");
    let accounts = accounts_of(&db).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = racing_connections(&database, &db, 8)
        .await
        .into_iter()
        .enumerate()
        .map(|(index, db)| {
            let (store, barrier, accounts) = (store.clone(), barrier.clone(), accounts.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                let account = AccountId::new(100 + i64::try_from(index).expect("index"));
                link_with(
                    &db,
                    &accounts,
                    &store,
                    account,
                    GITHUB,
                    (ISSUER, "shared"),
                    ProfileSnapshot::default(),
                )
                .await
            })
        })
        .collect();
    let mut outcomes = Vec::new();
    for task in tasks {
        outcomes.push(task.await.expect("task").expect("every link decides"));
    }
    let linked = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, LinkOutcome::Linked(_)))
        .count();
    let taken = outcomes
        .iter()
        .filter(|outcome| **outcome == LinkOutcome::IdentityTaken)
        .count();
    assert_eq!((linked, taken), (1, 7), "{outcomes:?}");
    assert_eq!(row_count(&db).await, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A link that waits on another's uncommitted insert of the same key reads the winner's row
/// after it commits: `IdentityTaken`, never a unique-violation error. The first link pauses
/// after its insert; on `PostgreSQL` and `MySQL` the second is seen waiting.
async fn a_waiting_link_reads_the_winner(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let mut connections = racing_connections(&database, &db, 2).await;
    let (second, first) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let accounts = accounts_of(&db).await;
    let scenario = Scenario::new();
    let inserted = scenario
        .arm("external_auth_identities.link.inserted")
        .expect("arm");
    let winner = scenario.spawn("first", {
        let (store, accounts) = (store.clone(), accounts.clone());
        async move {
            link_with(
                &first,
                &accounts,
                &store,
                ALICE,
                GITHUB,
                (ISSUER, "k"),
                ProfileSnapshot::default(),
            )
            .await
        }
    });
    let paused = inserted.reached().await.expect("first inserted");
    inserted.pass(1);
    let session = Session::of(&second).await.unwrap();
    let loser = scenario.spawn("second", {
        let store = store.clone();
        async move {
            link_with(
                &second,
                &accounts,
                &store,
                BOB,
                MIRROR,
                (ISSUER, "k"),
                ProfileSnapshot::default(),
            )
            .await
        }
    });
    // Joined in a task of its own, so the probe can poll it as the contender.
    let mut loser = tokio::spawn(loser.join());
    // `SQLite` has no session to observe (its racing connections share the writer pool).
    if let Some(session) = session {
        wait_for_lock_waiter(&db, &[session], &mut loser, "link waits").await;
    }
    paused.release();
    assert!(matches!(
        winner.join().await.expect("join").expect("first"),
        LinkOutcome::Linked(_)
    ));
    assert_eq!(
        loser.await.expect("task").expect("join").expect("second"),
        LinkOutcome::IdentityTaken
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A link whose callback fails afterwards rolls back with it.
async fn a_link_rolls_back_with_the_transaction(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let (namespace, subject) = (ns(ISSUER), sub("rolled"));
    let accounts = accounts_of(&db).await;
    let result: Outcome<()> = with_transaction(&AuthConnection::new(&db), async |auth| {
        let held = hold(&accounts, auth, ALICE).await.advance::<Identity>();
        let outcome = store
            .link_in(
                held.auth(),
                NewIdentity {
                    provider: GITHUB,
                    namespace: &namespace,
                    subject: &subject,
                    profile: ProfileSnapshot::default(),
                },
            )
            .await?;
        assert!(matches!(outcome, LinkOutcome::Linked(_)));
        Err(ExternalAuthStoreError::Clock)
    })
    .await;
    assert!(matches!(result, Err(ExternalAuthStoreError::Clock)));
    assert_eq!(row_count(&db).await, 0);
    db.close().await.expect("close");
    database.cleanup().await;
}

// --- Reads and deletes ---------------------------------------------------------------------------

/// Pages are ordered by link time then id, hold at most the limit (clamped to the maximum), never
/// repeat or skip an identity when one is unlinked between pages, and show only the account's.
async fn pages_are_stable(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let mut expected = Vec::new();
    for (index, time) in [T0, T0, T0 + 1, T0 + 2, T0 + 2].into_iter().enumerate() {
        clock.set(time);
        let provider = ProviderId::new(10 + i64::try_from(index).expect("index"));
        expected.push(linked(&db, &store, ALICE, provider, (ISSUER, &format!("a{index}"))).await);
    }
    linked(&db, &store, BOB, GITHUB, (ISSUER, "bob")).await;
    let two = NonZeroU32::new(2).expect("limit");
    let first = store
        .list_for_account(ALICE, None, two)
        .await
        .expect("first");
    assert_eq!(first.items, expected[..2]);
    let cursor = first.next.expect("more");
    assert_eq!(cursor, expected[1].cursor());
    // Unlinking a seen identity changes nothing ahead of the cursor.
    assert!(
        unlink(&db, &store, ALICE, expected[0].id)
            .await
            .expect("unlink")
    );
    let second = store
        .list_for_account(ALICE, Some(cursor), two)
        .await
        .expect("second");
    assert_eq!(second.items, expected[2..4]);
    let third = store
        .list_for_account(ALICE, second.next, two)
        .await
        .expect("third");
    assert_eq!(third.items, expected[4..]);
    assert_eq!(third.next, None);
    let all = store
        .list_for_account(ALICE, None, NonZeroU32::MAX)
        .await
        .expect("clamped");
    assert_eq!(all.items, expected[1..]);
    assert_eq!(MAX_IDENTITY_PAGE, 100);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An oversized page request returns exactly [`MAX_IDENTITY_PAGE`] identities and a cursor, and
/// the next page the rest: 103 identities of one account, all linked in the same second (so the
/// order is by id).
async fn an_oversized_page_is_clamped(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let mut expected = Vec::new();
    for index in 0..103_i64 {
        expected.push(
            linked(
                &db,
                &store,
                CAROL,
                ProviderId::new(1_000 + index),
                (ISSUER, &format!("c{index}")),
            )
            .await,
        );
    }
    let first = store
        .list_for_account(CAROL, None, NonZeroU32::MAX)
        .await
        .expect("first");
    assert_eq!(first.items.len(), 100);
    assert_eq!(first.items, expected[..100]);
    let cursor = first.next.expect("a cursor past the clamp");
    assert_eq!(cursor, expected[99].cursor());
    let rest = store
        .list_for_account(CAROL, Some(cursor), NonZeroU32::MAX)
        .await
        .expect("rest");
    assert_eq!(rest.items, expected[100..]);
    assert_eq!(rest.next, None);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Account deletion removes the held account's identities only; provider deletion, in a
/// transaction holding no account, removes the provider's identities of every account.
async fn deletes_replace_the_cascades(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    linked(&db, &store, ALICE, GITHUB, (ISSUER, "a1")).await;
    linked(&db, &store, ALICE, MIRROR, (ISSUER, "a2")).await;
    linked(&db, &store, BOB, GITHUB, (ISSUER, "b1")).await;
    let bob_mirror = linked(&db, &store, BOB, MIRROR, (ISSUER, "b2")).await;
    let accounts = accounts_of(&db).await;
    let removed: Outcome<u64> = with_transaction(&AuthConnection::new(&db), async |auth| {
        let held = hold(&accounts, auth, ALICE).await.advance::<Identity>();
        store.delete_account_in(held.auth()).await
    })
    .await;
    assert_eq!(removed.expect("delete account"), 2);
    assert_eq!(row_count(&db).await, 2);
    let removed: Outcome<u64> = with_transaction(&AuthConnection::new(&db), async |auth| {
        let anonymous: AuthTxn<'_, Identity, NoAccount> = auth.advance();
        store.delete_for_provider_in(&anonymous, GITHUB).await
    })
    .await;
    assert_eq!(removed.expect("delete provider"), 1);
    assert_eq!(find(&store, (ISSUER, "b1")).await, None);
    assert_eq!(find(&store, (ISSUER, "b2")).await, Some(bob_mirror));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D6: with the table dropped at runtime, a database error's `Display` has no driver text and its
/// `source()` is the classified `DbError`, whose `Debug` and chain print none either (#261).
async fn database_errors_hide_driver_text(backend: Backend) {
    let (database, db) = backend.open().await;
    let (store, _) = stores(&db, SecondsClock::at(T0)).await;
    db.execute_sql(&format!("DROP TABLE {TABLE}"))
        .await
        .expect("drop");
    let error = store
        .find(&ns(ISSUER), &sub("x"))
        .await
        .expect_err("no table");
    assert_eq!(
        error.to_string(),
        "the external auth database operation failed"
    );
    let source = std::error::Error::source(&error).expect("source");
    assert!(source.downcast_ref::<aster_forge_db::DbError>().is_some());
    let shown = rendered(&error);
    assert!(!shown.contains(TABLE), "{shown}");
    db.close().await.expect("close");
    database.cleanup().await;
}

// --- Backends ------------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_set_makes_the_store_ready(backend).await;
    link_and_sign_in_round_trip(backend).await;
    link_outcomes_follow_the_unique_keys(backend).await;
    identity_keys_are_exact(backend).await;
    key_lengths_are_limited(backend).await;
    the_provider_fence(backend).await;
    a_sign_in_is_fenced_on_the_found_identity(backend).await;
    a_sign_in_waits_for_an_unlink(backend).await;
    if backend != Backend::Sqlite {
        a_sign_in_reads_the_clock_after_the_lock(backend).await;
    }
    concurrent_links_of_one_identity(backend).await;
    a_waiting_link_reads_the_winner(backend).await;
    a_link_rolls_back_with_the_transaction(backend).await;
    pages_are_stable(backend).await;
    an_oversized_page_is_clamped(backend).await;
    deletes_replace_the_cascades(backend).await;
    database_errors_hide_driver_text(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_identities() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_identities() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_identities() {
    contract(Backend::MySql).await;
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
