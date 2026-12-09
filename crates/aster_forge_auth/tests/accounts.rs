//! The account table through the public API, on every backend (`SQLite` always; `PostgreSQL` and
//! `MySQL` with `database-container-tests`). The table is created only by the accounts domain's
//! migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the accounts set makes the store ready; without it the store refuses
//!   to connect, naming the table, and creates nothing.
//! - **Creation**: inserts without reading first; a taken name (also a deleted account's) or a
//!   live address is an outcome that leaves the transaction usable; one winner under concurrency.
//!   A registration with a taken address holds its name, which answers as an account would.
//! - **Locks**: every lock decides on the row it read under the lock and reads the clock after it;
//!   a first factor and a session count only while the account may sign in at their version, and
//!   recency is judged at the lock.
//! - **Proofs**: a session proof takes only the token kinds and restrictions it allows.
//! - **Writes and reads**: the session version advances or is refused when exhausted, the rehash
//!   compares the old hash, and no read but `any_ever_in` sees a deleted account.

use aster_forge_db::ExecuteSql as _;
mod database_support;

use std::sync::Arc;

use aster_forge_auth::accounts::{
    Account, AccountLock, AccountStore, AccountStoreError, Created, FirstFactor, NewAccount,
    NewStanding, NoSecondFactors, PasskeyVerification, Recency, SessionKind, SessionLock,
    SessionProof, SignInLock,
};
use aster_forge_auth::stage::Mfa;
use aster_forge_auth::{
    ACCOUNTS_DOMAIN, AccountId, AuthConnection, AuthTokenPair, AuthTokenType, JwtDomain, JwtKey,
    JwtLeeway, JwtSigner, JwtVerifier, PasswordHash, PasswordHashConcurrency, PasswordHashRuntime,
    RandomIdSource, Restriction, SessionId, TokenLifetime, TokenLifetimes, VerifiedToken,
};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
#[cfg(feature = "database-container-tests")]
use aster_forge_db::clock::LockAwareClock;
#[cfg(feature = "database-container-tests")]
use aster_forge_db::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::schema::{ForgeReady, ForgeStore as _, SchemaGap, TableSpec};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, ForgeMigrationsError, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::time::{ManualClock, TimeSource};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::username::{Username, UsernamePolicy};
use chrono::{DateTime, Utc};
use database_support::{Backend, NoProduct, independent_connections, lock};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_auth_accounts";
/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

// --- Store, names, hashes --------------------------------------------------------------------------

/// The product startup with the accounts domain extended, its store reading `clock`.
async fn migrate(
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
async fn ready_store(db: &DatabaseConnection, clock: Arc<dyn TimeSource>) -> AccountStore {
    let ready = migrate(db, clock).await.expect("migrate");
    AccountStore::connect_with(
        &ready,
        aster_forge_auth::accounts::RegistrationWindow::secs::<3600>(),
    )
    .expect("store")
}

/// An empty database on `backend` with a ready store on a manual clock at [`T0`].
async fn open(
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

async fn close(database: TestDatabase, db: DatabaseConnection) {
    db.close().await.expect("close");
    database.cleanup().await;
}

const POLICY: UsernamePolicy = UsernamePolicy::ASCII_4_TO_16;

fn name(text: &str) -> Username {
    POLICY.parse(text).expect("username")
}

fn address(text: &str) -> NormalizedEmail {
    NormalizedEmail::parse(text).expect("address")
}

/// A hasher with a work factor cheap enough for tests.
fn hasher() -> PasswordHashRuntime {
    PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32).expect("work factor"),
            PasswordHashVerificationLimits::new(64, 1, 1, 32).expect("limits"),
        )
        .expect("policy"),
    )
}

async fn hash(password: &str) -> PasswordHash {
    hasher().hash_password(password).await.expect("hash")
}

// --- Transactions ---------------------------------------------------------------------------------

/// What [`create`] did, outside the transaction.
#[derive(Debug)]
enum Made {
    New(Account),
    UsernameTaken,
    EmailTaken,
}

impl Made {
    fn account(self) -> Account {
        match self {
            Self::New(account) => account,
            other => panic!("expected a new account, got {other:?}"),
        }
    }
}

/// Creates an account in its own transaction.
async fn create(db: &DatabaseConnection, store: &AccountStore, new: NewAccount<'_>) -> Made {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(match store.create(auth, new).await? {
            Created::Held(held) => Made::New(held.account().clone()),
            Created::UsernameTaken => Made::UsernameTaken,
            Created::EmailTaken(_) => Made::EmailTaken,
        })
    })
    .await
    .expect("create")
}

/// A new account with `username`, `email` and `standing`, password `pw`.
async fn create_with(
    db: &DatabaseConnection,
    store: &AccountStore,
    username: &str,
    email: &str,
    standing: NewStanding,
) -> Made {
    let (username, email, password) = (name(username), address(email), hash("pw").await);
    create(
        db,
        store,
        NewAccount {
            username: &username,
            email: &email,
            password: &password,
            standing,
            must_change_password: false,
        },
    )
    .await
}

/// `alice` (`alice@example.com`), who may sign in.
async fn alice(db: &DatabaseConnection, store: &AccountStore) -> Account {
    create_with(
        db,
        store,
        "alice",
        "alice@example.com",
        NewStanding::Assumed,
    )
    .await
    .account()
}

/// [`AccountStore::lock`] in its own transaction: the row read under the lock.
async fn locked(db: &DatabaseConnection, store: &AccountStore, id: AccountId) -> Option<Account> {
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
async fn signed_in(
    db: &DatabaseConnection,
    store: &AccountStore,
    by: &FirstFactor,
) -> Option<Account> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(match store.lock_first_factor(auth, by).await? {
            SignInLock::Pending(pending) => Some(pending.account().clone()),
            SignInLock::Refused => None,
        })
    })
    .await
    .expect("lock first factor")
}

/// [`AccountStore::lock_session`] in its own transaction.
async fn in_session<P: SessionKind>(
    db: &DatabaseConnection,
    store: &AccountStore,
    by: &P,
    recency: Recency,
) -> Option<Account> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(match store.lock_session(auth, by, recency).await? {
            SessionLock::Held(held) => Some(held.account().clone()),
            SessionLock::SignInAgain => None,
        })
    })
    .await
    .expect("lock session")
}

/// "Sign out everywhere" for `id`, committed.
async fn bump(db: &DatabaseConnection, store: &AccountStore, id: AccountId) {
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

async fn execute(db: &DatabaseConnection, sql: &str) {
    db.execute_sql(sql).await.expect("statement");
}

/// Marks `id` deleted the way the store will once it deletes accounts (#230): address, standing
/// and hash cleared, disabled, sessions ended, name kept.
async fn mark_deleted(db: &DatabaseConnection, id: AccountId) {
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
async fn scalar<T: sea_orm::TryGetable>(db: &DatabaseConnection, sql: &str) -> Option<T> {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        sql.to_owned(),
    ))
    .await
    .expect("query")
    .map(|row| row.try_get_by_index::<T>(0).expect("value"))
}

async fn row_count(db: &DatabaseConnection) -> i64 {
    scalar::<i64>(db, &format!("SELECT COUNT(*) FROM {TABLE}"))
        .await
        .expect("one row")
}

async fn stored_hash(db: &DatabaseConnection, id: AccountId) -> Option<String> {
    scalar::<Option<String>>(
        db,
        &format!("SELECT password_hash FROM {TABLE} WHERE id = {id}"),
    )
    .await
    .expect("a row")
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

// --- Tokens ---------------------------------------------------------------------------------------

const KEY: &[u8] = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const LIFETIMES: TokenLifetimes = TokenLifetimes {
    access: TokenLifetime::secs::<60>(),
    refresh: TokenLifetime::secs::<600>(),
};

fn jwt_domain() -> JwtDomain {
    JwtDomain::new("issuer", "local-web").expect("domain")
}

/// A token pair for `account`'s current session version, issued at `issued`.
fn tokens(account: &Account, restriction: Restriction, issued: i64) -> AuthTokenPair {
    JwtSigner::new(
        JwtKey::hmac(KEY).expect("key"),
        jwt_domain(),
        Arc::new(ManualClock::new(at(issued))),
        Arc::new(RandomIdSource),
    )
    .issue(
        account.public_id(),
        SessionId::new("session-1").expect("session id"),
        account.session_version(),
        restriction,
        LIFETIMES,
    )
    .expect("issue")
}

/// `token` verified as `kind` at `now`.
fn verified(token: &str, kind: AuthTokenType, now: i64) -> VerifiedToken {
    JwtVerifier::new(
        JwtKey::hmac(KEY).expect("key"),
        jwt_domain(),
        JwtLeeway::secs::<0>(),
        Arc::new(ManualClock::new(at(now))),
    )
    .verify(token, kind)
    .expect("verify")
}

/// An unrestricted session of `account`, signed in at `signed_in`, with an access token issued
/// then.
fn session_of(account: &Account, signed_in: i64) -> SessionProof {
    let pair = tokens(account, Restriction::None, signed_in);
    SessionProof::new(
        &verified(&pair.access_token, AuthTokenType::Access, signed_in),
        account,
        at(signed_in),
    )
    .expect("a session proof")
}

// --- Backends -------------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_accounts_set_makes_the_store_ready(backend).await;
    without_the_accounts_domain_the_store_names_its_table(backend).await;
    compared_columns_are_byte_exact(backend).await;
    a_corrupt_row_is_refused_not_guessed(backend).await;
    a_new_account_is_returned_locked(backend).await;
    taken_names_and_addresses_are_outcomes(backend).await;
    a_refused_create_leaves_the_transaction_usable(backend).await;
    concurrent_creates_of_one_name_have_one_winner(backend).await;
    concurrent_creates_of_one_address_have_one_winner(backend).await;
    a_hold_answers_as_an_account_would(backend).await;
    a_hold_renewed_during_upkeep_survives(backend).await;
    a_lagging_id_sequence_is_retried(backend).await;
    a_lock_finds_live_accounts_only(backend).await;
    a_first_factor_counts_only_at_its_version(backend).await;
    without_second_factors_a_first_factor_signs_in(backend).await;
    a_session_is_judged_under_the_lock(backend).await;
    session_proofs_take_only_what_they_allow(backend).await;
    a_refreshed_session_is_as_recent_as_its_sign_in(backend).await;
    restricted_sessions_lock_through_their_own_proof(backend).await;
    a_password_passes_through_the_verifier(backend).await;
    an_account_that_may_not_sign_in_is_absent_at_sign_in(backend).await;
    bumping_the_session_version_ends_sessions(backend).await;
    an_exhausted_session_version_is_refused(backend).await;
    the_rehash_compares_the_old_hash(backend).await;
    a_deleted_account_is_invisible_to_every_read(backend).await;
    an_administrator_is_judged_and_the_target_held(backend).await;
    a_purge_locks_deleted_accounts_only(backend).await;
    an_administrator_ends_another_accounts_sessions(backend).await;
    an_administrator_may_need_a_recent_sign_in(backend).await;
    many_accounts_are_read_by_id(backend).await;
    filters_count_live_accounts(backend).await;
    pages_walk_every_order(backend).await;
    a_product_scope_and_restriction_meet_the_filter(backend).await;
    deleted_accounts_page_and_label(backend).await;
    an_unreadable_row_is_set_aside(backend).await;
    search_terms_match_what_they_spell(backend).await;
    more_ids_than_one_statement_takes(backend).await;
    pages_follow_the_databases_order(backend).await;
    a_cursor_survives_its_accounts_deletion(backend).await;
    paging_passes_pages_of_unreadable_rows(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_accounts() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_accounts() {
    contract(Backend::Postgres).await;
    recency_reads_the_clock_after_the_lock_wait(Backend::Postgres).await;
    a_lock_decides_on_what_committed_while_it_waited(Backend::Postgres).await;
    the_rehash_waits_for_a_password_change(Backend::Postgres).await;
    administrators_lock_in_ascending_id_order(Backend::Postgres).await;
    a_deletion_that_commits_while_the_purge_waits_is_held(Backend::Postgres).await;
    an_administrator_whose_sessions_end_while_waiting_signs_in_again(Backend::Postgres).await;
    the_administrator_reads_the_clock_after_both_locks(Backend::Postgres).await;
    a_concurrent_create_of_a_held_name_waits(Backend::Postgres, false).await;
    a_concurrent_create_of_a_held_name_waits(Backend::Postgres, true).await;
    the_upkeep_skips_a_claimed_name(Backend::Postgres).await;
    registrations_with_one_taken_address_do_not_deadlock(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_accounts() {
    contract(Backend::MySql).await;
    recency_reads_the_clock_after_the_lock_wait(Backend::MySql).await;
    a_lock_decides_on_what_committed_while_it_waited(Backend::MySql).await;
    the_rehash_waits_for_a_password_change(Backend::MySql).await;
    administrators_lock_in_ascending_id_order(Backend::MySql).await;
    a_deletion_that_commits_while_the_purge_waits_is_held(Backend::MySql).await;
    an_administrator_whose_sessions_end_while_waiting_signs_in_again(Backend::MySql).await;
    the_administrator_reads_the_clock_after_both_locks(Backend::MySql).await;
    a_concurrent_create_of_a_held_name_waits(Backend::MySql, false).await;
    a_concurrent_create_of_a_held_name_waits(Backend::MySql, true).await;
    the_upkeep_skips_a_claimed_name(Backend::MySql).await;
    registrations_with_one_taken_address_do_not_deadlock(Backend::MySql).await;
}

#[path = "accounts/admin.rs"]
mod admin;
#[path = "accounts/create.rs"]
mod create;
#[path = "accounts/holds.rs"]
mod holds;
#[path = "accounts/lists.rs"]
mod lists;
#[path = "accounts/lists_edges.rs"]
mod lists_edges;
#[path = "accounts/locks.rs"]
mod locks;
#[path = "accounts/product_role.rs"]
mod product_role;
#[path = "accounts/proofs.rs"]
mod proofs;
#[path = "accounts/schema.rs"]
mod schema;
#[path = "accounts/writes.rs"]
mod writes;

#[cfg(feature = "database-container-tests")]
use admin::{
    a_deletion_that_commits_while_the_purge_waits_is_held,
    administrators_lock_in_ascending_id_order,
    an_administrator_whose_sessions_end_while_waiting_signs_in_again,
    the_administrator_reads_the_clock_after_both_locks,
};
use admin::{
    a_purge_locks_deleted_accounts_only, an_administrator_ends_another_accounts_sessions,
    an_administrator_is_judged_and_the_target_held, an_administrator_may_need_a_recent_sign_in,
};
use create::{
    a_lagging_id_sequence_is_retried, a_new_account_is_returned_locked,
    a_refused_create_leaves_the_transaction_usable,
    concurrent_creates_of_one_address_have_one_winner,
    concurrent_creates_of_one_name_have_one_winner, taken_names_and_addresses_are_outcomes,
};
#[cfg(feature = "database-container-tests")]
use holds::{
    a_concurrent_create_of_a_held_name_waits, registrations_with_one_taken_address_do_not_deadlock,
    the_upkeep_skips_a_claimed_name,
};
use holds::{a_hold_answers_as_an_account_would, a_hold_renewed_during_upkeep_survives};
use lists::{
    a_product_scope_and_restriction_meet_the_filter, deleted_accounts_page_and_label,
    filters_count_live_accounts, many_accounts_are_read_by_id, pages_walk_every_order,
};
use lists_edges::{
    a_cursor_survives_its_accounts_deletion, an_unreadable_row_is_set_aside,
    more_ids_than_one_statement_takes, pages_follow_the_databases_order,
    paging_passes_pages_of_unreadable_rows, search_terms_match_what_they_spell,
};
use locks::{
    a_first_factor_counts_only_at_its_version, a_lock_finds_live_accounts_only,
    a_session_is_judged_under_the_lock, without_second_factors_a_first_factor_signs_in,
};
#[cfg(feature = "database-container-tests")]
use locks::{
    a_lock_decides_on_what_committed_while_it_waited, recency_reads_the_clock_after_the_lock_wait,
};
use proofs::{
    a_password_passes_through_the_verifier, a_refreshed_session_is_as_recent_as_its_sign_in,
    an_account_that_may_not_sign_in_is_absent_at_sign_in,
    restricted_sessions_lock_through_their_own_proof, session_proofs_take_only_what_they_allow,
};
use schema::{
    a_corrupt_row_is_refused_not_guessed, compared_columns_are_byte_exact,
    the_accounts_set_makes_the_store_ready, without_the_accounts_domain_the_store_names_its_table,
};
#[cfg(feature = "database-container-tests")]
use writes::the_rehash_waits_for_a_password_change;
use writes::{
    a_deleted_account_is_invisible_to_every_read, an_exhausted_session_version_is_refused,
    bumping_the_session_version_ends_sessions, the_rehash_compares_the_old_hash,
};
