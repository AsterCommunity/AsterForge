//! The account store and the session store as the account and session tests use them: a migrated
//! database on a hand-set clock, accounts created the real way, and sessions issued from a
//! completed sign-in.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::sync::Arc;

use aster_forge_db::ExecuteSql as _;

use crate::database_support::{Backend, NoProduct, lock};
use aster_forge_auth::accounts::test_support::create_account;
use aster_forge_auth::accounts::{
    Account, AccountLock, AccountStore, AccountStoreError, Created, NewAccount,
};
use aster_forge_auth::credentials::{PasswordHash, PasswordHashConcurrency, PasswordHashRuntime};
use aster_forge_auth::sessions::SessionLock;
use aster_forge_auth::sessions::{
    IssuedSession, LiveRequest, Recency, SessionKind, SessionProof, SessionTokens, Sessions,
};
use aster_forge_auth::sign_in::SignInLock;
use aster_forge_auth::sign_in::{
    FirstFactor, NoSecondFactors, PasskeyVerification, SecondFactorInput,
};
use aster_forge_auth::tokens::{
    AuthTokenPair, JwtDomain, JwtKey, JwtLeeway, JwtVerifier, TokenLifetime, TokenLifetimes,
};
use aster_forge_auth::{AccountId, AuthConnection};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, ForgeMigrationsError, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::time::{ManualClock, TimeSource};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::{Username, UsernamePolicy};
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

pub const TABLE: &str = "aster_forge_auth_accounts";
/// 2027-01-15T08:00:00Z.
pub const T0: i64 = 1_800_000_000;

pub fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

// --- Store, names, hashes --------------------------------------------------------------------------

/// The product startup with the accounts domain extended, its store reading `clock`.
pub async fn migrate(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock),
    )
    .await
}

/// The store over a migrated database, reading `clock` (each call migrates again, which finds
/// nothing to run, so a test can have stores on several clocks).
pub async fn ready_store(db: &DatabaseConnection, clock: Arc<dyn TimeSource>) -> AccountStore {
    let ready = migrate(db, clock).await.expect("migrate");
    AccountStore::connect(&ready, ()).expect("store")
}

/// An empty database on `backend` with a ready store on a manual clock at [`T0`].
pub async fn open(
    backend: Backend,
) -> (
    TestDatabase,
    DatabaseConnection,
    AccountStore,
    Arc<ManualClock>,
) {
    let (database, db) = backend.open().await;
    let clock = Arc::new(ManualClock::new(at(T0)));
    let store = ready_store(&db, clock.clone()).await;
    (database, db, store, clock)
}

pub async fn close(database: TestDatabase, db: DatabaseConnection) {
    db.close().await.expect("close");
    database.cleanup().await;
}

pub const POLICY: UsernamePolicy = UsernamePolicy::ASCII_4_TO_16;

pub fn name(text: &str) -> Username {
    POLICY.parse(text).expect("username")
}

pub fn address(text: &str) -> NormalizedEmail {
    NormalizedEmail::parse(text).expect("address")
}

/// A hasher with a work factor cheap enough for tests.
pub fn hasher() -> PasswordHashRuntime {
    PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32).expect("work factor"),
            PasswordHashVerificationLimits::new(64, 1, 1, 32).expect("limits"),
        )
        .expect("policy"),
    )
}

pub async fn hash(password: &str) -> PasswordHash {
    hasher().hash_password(password).await.expect("hash")
}

// --- Transactions ---------------------------------------------------------------------------------

/// What [`create`] did, outside the transaction.
#[derive(Debug)]
pub enum Made {
    New(Account),
    UsernameTaken,
    EmailTaken,
}

impl Made {
    pub fn account(self) -> Account {
        match self {
            Self::New(account) => account,
            other => panic!("expected a new account, got {other:?}"),
        }
    }
}

/// Creates an account in its own transaction.
pub async fn create(db: &DatabaseConnection, store: &AccountStore, new: NewAccount<'_>) -> Made {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(match create_account(store, auth, new).await? {
            Created::Held(held) => Made::New(held.account().clone()),
            Created::UsernameTaken => Made::UsernameTaken,
            Created::EmailTaken(_) => Made::EmailTaken,
            Created::SignInAgain | Created::Refused => {
                unreachable!("the test support judges no actor and asks no product")
            }
        })
    })
    .await
    .expect("create")
}

/// A new assumed account with `username` and `email`, password `pw`.
pub async fn create_with(
    db: &DatabaseConnection,
    store: &AccountStore,
    username: &str,
    email: &str,
) -> Made {
    let (username, email, password) = (name(username), address(email), hash("pw").await);
    create(
        db,
        store,
        NewAccount {
            username: &username,
            email: &email,
            password: &aster_forge_auth::accounts::test_support::new_password_hash(
                password.clone(),
            ),
            must_change_password: false,
            status: aster_forge_auth::accounts::AccountStatus::Active,
        },
    )
    .await
}

/// A new account with `username` and `email`, password `pw`, awaiting activation without a
/// registration window, as an import leaves one: only a registration (`AccountFlows::register_in`,
/// feature `accounts`) gives a window, and these tests need only the standing.
pub async fn awaiting_activation(
    db: &DatabaseConnection,
    store: &AccountStore,
    username: &str,
    email: &str,
) -> Account {
    let account = create_with(db, store, username, email).await.account();
    execute(
        db,
        &format!(
            "UPDATE {TABLE} SET email_standing = 'awaiting_activation' WHERE id = {}",
            account.id().get()
        ),
    )
    .await;
    store
        .find_in(db, account.id())
        .await
        .expect("find")
        .expect("the new account")
}

/// `alice` (`alice@example.com`), who may sign in.
pub async fn alice(db: &DatabaseConnection, store: &AccountStore) -> Account {
    create_with(db, store, "alice", "alice@example.com")
        .await
        .account()
}

/// [`AccountStore::lock`] in its own transaction: the row read under the lock.
pub async fn locked(
    db: &DatabaseConnection,
    store: &AccountStore,
    id: AccountId,
) -> Option<Account> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(match store.lock(auth, id).await? {
            AccountLock::Held(held) => Some(held.account().clone()),
            AccountLock::NotFound => None,
        })
    })
    .await
    .expect("lock")
}

/// [`AccountStore::lock_first_factor`] in its own transaction: the account a pending sign-in
/// locked.
pub async fn signed_in(
    db: &DatabaseConnection,
    store: &AccountStore,
    by: &FirstFactor,
) -> Option<Account> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(match store.lock_first_factor(auth, by).await? {
            SignInLock::Pending(pending) => Some(pending.account().clone()),
            SignInLock::Refused | SignInLock::AccessReviewInProgress => None,
        })
    })
    .await
    .expect("lock first factor")
}

/// [`AccountStore::lock_session`] in its own transaction.
pub async fn in_session<P: SessionKind>(
    db: &DatabaseConnection,
    store: &AccountStore,
    by: &P,
    recency: Recency,
) -> Option<Account> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(match store.lock_session(auth, by, recency).await? {
            SessionLock::Held(held) => Some(held.held().account().clone()),
            SessionLock::SignInAgain => None,
        })
    })
    .await
    .expect("lock session")
}

/// "Sign out everywhere" for `id`, committed.
pub async fn bump(db: &DatabaseConnection, store: &AccountStore, id: AccountId) {
    with_transaction(&AuthConnection::new(db), async |auth| {
        let AccountLock::Held(mut held) = store.lock(auth, id).await? else {
            panic!("a live account");
        };
        store.bump_session_version(&mut held).await.map(drop)
    })
    .await
    .expect("bump");
}

// --- Raw SQL (the entity is crate-private) ----------------------------------------------------------

pub async fn execute(db: &DatabaseConnection, sql: &str) {
    db.execute_sql(sql).await.expect("statement");
}

/// Marks `id` deleted the way the store will once it deletes accounts (#230): address, standing
/// and hash cleared, disabled, sessions ended, name kept.
pub async fn mark_deleted(db: &DatabaseConnection, id: AccountId) {
    execute(
        db,
        &format!(
            "UPDATE {TABLE} SET deleted_at = updated_at, email = NULL, email_standing = NULL, \
             email_proven_at = NULL, pending_email = NULL, password_hash = NULL, \
             status = 'disabled', session_version = session_version + 1 WHERE id = {id}"
        ),
    )
    .await;
}

/// A single column of one row, by raw SQL.
pub async fn scalar<T: sea_orm::TryGetable>(db: &DatabaseConnection, sql: &str) -> Option<T> {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        sql.to_owned(),
    ))
    .await
    .expect("query")
    .map(|row| row.try_get_by_index::<T>(0).expect("value"))
}

pub async fn row_count(db: &DatabaseConnection) -> i64 {
    scalar::<i64>(db, &format!("SELECT COUNT(*) FROM {TABLE}"))
        .await
        .expect("one row")
}

pub async fn stored_hash(db: &DatabaseConnection, id: AccountId) -> Option<String> {
    scalar::<Option<String>>(
        db,
        &format!("SELECT password_hash FROM {TABLE} WHERE id = {id}"),
    )
    .await
    .expect("a row")
}

pub async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

// --- Tokens ---------------------------------------------------------------------------------------

pub const KEY: &[u8] = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// A session lives a day unless refreshed, longer than every clock move of these tests.
pub const LIFETIMES: TokenLifetimes = TokenLifetimes {
    access: TokenLifetime::secs::<60>(),
    refresh: TokenLifetime::secs::<86_400>(),
};

pub fn jwt_domain() -> JwtDomain {
    JwtDomain::new("issuer", "local-web").expect("domain")
}

/// The signer and verifier of the tests' sessions, verifying at `now`.
pub fn session_tokens(now: i64) -> SessionTokens {
    SessionTokens::new(JwtVerifier::new(
        JwtKey::hmac(KEY).expect("key"),
        jwt_domain(),
        JwtLeeway::secs::<0>(),
        Arc::new(ManualClock::new(at(now))),
    ))
    .expect("a key long enough")
}

/// The session store over `db`, its rows dated by a clock at `now`, verifying tokens at `now`.
pub async fn sessions_at(db: &DatabaseConnection, now: i64) -> Sessions {
    let ready = migrate(db, Arc::new(ManualClock::new(at(now))))
        .await
        .expect("migrate");
    Sessions::connect(&ready, session_tokens(now))
        .await
        .expect("session store")
}

/// A session of `account` issued the real way at `signed_in` (a passkey with user verification,
/// no second factors): its tokens, and the live request its access token makes.
pub async fn live_session(
    db: &DatabaseConnection,
    account: &Account,
    signed_in: i64,
) -> (AuthTokenPair, LiveRequest) {
    let tokens = issued_session(db, account, signed_in).await.into_tokens();
    let live = sessions_at(db, signed_in)
        .await
        .live(&tokens.access_token)
        .await
        .expect("live read")
        .expect("live");
    (tokens, live)
}

/// A session of `account` issued the real way at `signed_in`, as [`live_session`] issues it.
pub async fn issued_session(
    db: &DatabaseConnection,
    account: &Account,
    signed_in: i64,
) -> IssuedSession {
    let ready = migrate(db, Arc::new(ManualClock::new(at(signed_in))))
        .await
        .expect("migrate");
    let accounts = AccountStore::connect(&ready, ()).expect("store");
    let sessions = sessions_at(db, signed_in).await;
    let no_second = NoSecondFactors::connect(&ready)
        .await
        .expect("no second factors");
    let factor = FirstFactor::passkey(account, PasskeyVerification::UserVerified);
    with_transaction(&AuthConnection::new(db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("the account may sign in");
        };
        let signed_in = no_second
            .sign_in(pending, SecondFactorInput::None)
            .await?
            .expect("signed in");
        let (_, issued) = sessions.issue_in(signed_in, LIFETIMES).await?;
        Ok::<_, AccountStoreError>(issued)
    })
    .await
    .expect("issue")
}

/// An unrestricted session of `account`, signed in at `signed_in`, issued the real way.
pub async fn session_of(
    db: &DatabaseConnection,
    account: &Account,
    signed_in: i64,
) -> SessionProof {
    let (_, live) = live_session(db, account, signed_in).await;
    SessionProof::new(&live).expect("a session proof")
}
