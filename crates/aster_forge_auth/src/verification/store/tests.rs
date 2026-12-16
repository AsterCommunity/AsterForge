//! The verification token table through its store (crate-private: products reach it only through
//! the flows), on every backend (`SQLite` always; `PostgreSQL` and `MySQL` with
//! `database-container-tests`). The table is created only by the auth domain's migrations,
//! through `run_product_migrations`. A hand-set clock throughout.
//!
//! - **Startup contract**: the set makes the store ready, reruns are no-ops, and without it the
//!   store refuses to connect naming the table.
//! - **Issue**: no secret in any column, codes keyed (not a plain SHA-256), supersession, re-issue
//!   after consumption, purpose and subject binding, the account witness.
//! - **Mailing again**: a live link is mailed again until half its lifetime; a new target, binding
//!   or link key, a revoked or expired link gives a new link; the mail judges the locked row, not
//!   the plan (also two concurrent resends paused between plan and lock, `PostgreSQL` and
//!   `MySQL`).
//! - **Expiry and attempts**: `expires_at - 1` live and `expires_at` dead, the lifetime cap,
//!   attempt counting, malformed codes, a rollback restoring an attempt.
//! - **Concurrency**: one winner among concurrent consumers; concurrent issues all complete; the
//!   clock read after a lock wait (D1, `PostgreSQL` and `MySQL`, the wait seen in the lock-wait
//!   view); forced interleavings (pause points) of a consumer holding the row against a re-issue
//!   and a re-issue fencing a found link.
//! - **Cleanup**: revocation, account deletion, bounded expiry deletion; D6 error texts.
//! - **Events**: one DEBUG decision event per issue, check and cleanup, without a secret, a code
//!   or a subject (#294, `SQLite`).

use crate::verification::expiry::ExpiredRows as _;
use aster_forge_db::ExecuteSql as _;

use std::num::NonZeroU32;
use std::sync::Arc;

#[cfg(feature = "mfa")]
use super::super::secret::CodeHashKey;
use super::super::secret::LinkKey;
#[cfg(feature = "mfa")]
use super::{CodeVerdict, IssuedCode};
use super::{FoundLink, LinkPlan};
use super::{IssuedLink, LINK, Mailing, VerificationRecord, VerificationTokenStore, live, token};
use crate::AuthTxn;
use crate::accounts::AccountStore;
#[cfg(feature = "mfa")]
use crate::stage::AccountHeld;
use crate::stage::{Holder, Token};
use crate::testing::{Backend, NoProduct, hold, independent_connections, lock};
use crate::verification::VERIFICATION_DOMAIN;
#[cfg(feature = "mfa")]
use crate::verification::{CodeAttempts, CodeDigits, CodePolicy};
use crate::verification::{
    Lifetime, LinkSecret, TokenKeys, TokenTtl, VerificationField, VerificationFieldProblem,
    VerificationPurpose, VerificationStoreError, VerificationSubject, VerificationTarget,
};
use crate::{AccountId, AuthConnection};
use aster_forge_db::clock::{TxnClock, WaitBound};
#[cfg(feature = "mfa")]
use aster_forge_db::lock::Locked;
use aster_forge_db::schema::{ForgeReady, ForgeStore, SchemaGap};
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::clock::LockAwareClock;
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, ForgeMigrationsError, run_product_migrations};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimeSource;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait as _, QueryFilter as _, Statement};
use sea_orm_migration::prelude::SchemaManager;

/// Pins the clock of the store's lock-taking work to [`TxnClock`] (#852): each call fails to
/// compile if its function goes back to `&Clock` or `&self`, where `now_unlocked` compiles.
#[expect(dead_code, reason = "a compile-time pin; it never runs")]
fn lock_taking_work_reads_a_txn_clock<'a, H: Holder>(
    txn: &'a AuthTxn<'a, Token, H>,
    link_key: &'a LinkKey,
    clock: &'a TxnClock,
    plan: LinkPlan,
    lifetime: Lifetime,
    found: FoundLink,
) -> impl Sized + 'a {
    (
        VerificationTokenStore::mail_link_row(txn, link_key, clock, plan, lifetime),
        VerificationTokenStore::consume_link_row(txn, clock, found),
    )
}

/// As `lock_taking_work_reads_a_txn_clock`, for the codes.
#[cfg(feature = "mfa")]
#[expect(dead_code, reason = "a compile-time pin; it never runs")]
#[expect(
    clippy::too_many_arguments,
    reason = "every value the pinned functions take, so each call states its clock"
)]
fn code_work_reads_a_txn_clock<'a, S>(
    txn: &'a AuthTxn<'a, S, AccountHeld>,
    db: &'a sea_orm::DatabaseTransaction,
    code_key: &'a CodeHashKey,
    clock: &'a TxnClock,
    ensured: Locked<'a, token::Model>,
    purpose: &'a VerificationPurpose,
    subject: &'a VerificationSubject,
    policy: CodePolicy,
) -> impl Sized + 'a {
    (
        VerificationTokenStore::write_code(
            db, code_key, clock, ensured, purpose, subject, None, policy, 0,
        ),
        VerificationTokenStore::consume_account_code_row(
            txn, code_key, clock, purpose, subject, "",
        ),
    )
}

const TABLE: &str = "aster_forge_auth_verification_tokens";

/// A live account for each of `ids` that has no row yet.
async fn seed_accounts(db: &DatabaseConnection, ids: &[AccountId]) {
    crate::testing::seed_accounts(db, ids.iter().map(|id| id.get()))
        .await
        .expect("accounts");
}

/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;
const ALICE: AccountId = AccountId::new(7);
const BOB: AccountId = AccountId::new(8);
const RESET: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.test.password-reset"));
const EMAIL_CHANGE: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.test.email-change"));
const EMAIL_CODE: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.test.email-code"));

// --- Clock, store, transactions -----------------------------------------------------------------

/// A clock set by hand in whole Unix seconds, over utils' `ManualClock` (#219): the tests count
/// seconds, the store reads microseconds.
struct ManualClock(aster_forge_utils::time::ManualClock);

impl ManualClock {
    fn at(seconds: i64) -> Arc<Self> {
        Arc::new(Self(aster_forge_utils::time::ManualClock::new(at(seconds))))
    }

    fn set(&self, seconds: i64) {
        self.0.set(at(seconds));
    }

    fn advance(&self, seconds: i64) {
        self.0.advance(chrono::TimeDelta::seconds(seconds));
    }

    /// Moves the clock by `micros` microseconds, backwards for a negative value.
    fn advance_micros(&self, micros: i64) {
        self.0.advance(chrono::TimeDelta::microseconds(micros));
    }
}

impl TimeSource for ManualClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test time source that delegates to ManualClock"
    )]
    fn now(&self) -> DateTime<Utc> {
        self.0.now()
    }
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

fn ttl(seconds: u32) -> Lifetime {
    Lifetime::new(TokenTtl::try_from(u64::from(seconds)).expect("ttl"))
}

#[cfg(feature = "mfa")]
fn policy(attempts: u32) -> CodePolicy {
    let attempts = CodeAttempts::try_from(u64::from(attempts)).expect("attempts");
    CodePolicy::new(CodeDigits::new::<6>(), attempts, ttl(600))
}

/// The product's master key, which the token keys are derived from.
fn master(seed: char) -> aster_forge_crypto::MasterKey {
    aster_forge_crypto::MasterKey::new(seed.to_string().repeat(16) + &"0123456789abcdef".repeat(2))
        .expect("master key")
}

fn key() -> TokenKeys {
    TokenKeys::derive(&master('k'))
}

/// Mails a link as a product does: plan it under the account's lock, then mail it at the `Token`
/// stage (the live link again, or a new one).
async fn mail_link<H: crate::stage::Holder>(
    store: &VerificationTokenStore,
    token: &crate::AuthTxn<'_, Token, H>,
    purpose: &VerificationPurpose,
    subject: &VerificationSubject,
    target: Option<&VerificationTarget>,
    lifetime: Lifetime,
) -> Result<IssuedLink, VerificationStoreError> {
    let plan = store.plan_link_in(token, purpose, subject, target).await?;
    store.mail_link_in(token, plan, lifetime).await
}

/// The product startup with the auth domain extended, its stores reading `clock`.
async fn migrate(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new()
            .extend(crate::accounts::migrations())
            .extend(crate::verification::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock),
    )
    .await
}

/// The store over a migrated database, reading `clock` (each call migrates again, which finds
/// nothing to run, so a test can have stores on several clocks).
async fn ready_store(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
) -> VerificationTokenStore {
    let ready = migrate(db, clock).await.expect("migrate");
    seed_accounts(db, &[ALICE, BOB, AccountId::new(70)]).await;
    VerificationTokenStore::connect(&ready, key()).expect("store")
}

/// The account store a transaction locks its account with, on the system clock (the token store's
/// clock decides; the lock's reading is not used). Migrating again finds nothing to run.
async fn accounts_of(db: &DatabaseConnection) -> AccountStore {
    let ready = migrate(db, Arc::new(aster_forge_utils::time::SystemClock))
        .await
        .expect("migrate");
    AccountStore::connect(&ready, ()).expect("account store")
}

type Outcome<T> = Result<T, VerificationStoreError>;

/// Runs one token operation in its own auth transaction that locks `$account` first, with
/// `$subject` the account's subject and `$token` the `Token` stage. `Ok` commits; evaluates to
/// the callback's result.
macro_rules! as_account {
    ($db:expr, $account:expr, |$subject:ident, $token:ident| $body:expr) => {{
        let accounts = accounts_of($db).await;
        with_transaction(&AuthConnection::new($db), async |auth| {
            let held = hold(&accounts, auth, $account).await;
            let $subject = VerificationSubject::account_of(held.auth())?;
            let held = held.advance::<Token>();
            let $token = held.auth();
            $body.await
        })
        .await
    }};
}

/// One token operation in an anonymous auth transaction (no account held).
macro_rules! anonymous {
    ($db:expr, |$token:ident| $body:expr) => {{
        with_transaction(&AuthConnection::new($db), async |auth| {
            let $token = auth.advance::<Token>();
            $body.await
        })
        .await
    }};
}

async fn account_subject(db: &DatabaseConnection, account: AccountId) -> VerificationSubject {
    let accounts = accounts_of(db).await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        VerificationSubject::account_of(hold(&accounts, auth, account).await.auth())
    })
    .await
    .expect("subject")
}

async fn issue_link(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    account: AccountId,
    purpose: &VerificationPurpose,
    target: Option<&VerificationTarget>,
) -> IssuedLink {
    as_account!(db, account, |subject, token| mail_link(
        store,
        token,
        purpose,
        &subject,
        target,
        ttl(600)
    ))
    .expect("issue link")
}

/// A target no earlier code had, so a code starts with the policy's attempts.
#[cfg(feature = "mfa")]
fn code_target() -> VerificationTarget {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    VerificationTarget::new(format!("code{n}@example.com")).expect("target")
}

/// An account's code of `attempts` attempts, mailed to a new target.
#[cfg(feature = "mfa")]
async fn issue_code(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    account: AccountId,
    attempts: u32,
) -> IssuedCode {
    as_account!(db, account, |subject, token| store.reissue_code_in(
        token,
        &EMAIL_CODE,
        &subject,
        &code_target(),
        policy(attempts)
    ))
    .expect("issue code")
    .expect("a new target starts with the policy's attempts")
}

/// Finds and consumes a link in one go, as a confirmation does: `None` when either step refuses.
async fn confirm_link(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    purpose: &VerificationPurpose,
    secret: &str,
) -> Option<VerificationRecord> {
    let secret = LinkSecret::parse(secret)?;
    let found = store.find_link(purpose, &secret).await.expect("find")?;
    let account = found.subject().account().expect("an account link");
    as_account!(db, account, |_subject, token| store
        .consume_link_in(token, found))
    .expect("consume link")
}

#[cfg(feature = "mfa")]
async fn consume_code(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    account: AccountId,
    input: &str,
) -> CodeVerdict {
    as_account!(db, account, |subject, token| store.consume_account_code_in(
        token,
        &EMAIL_CODE,
        &subject,
        input
    ))
    .expect("consume code")
}

/// A code of six digits that is not `code`.
#[cfg(feature = "mfa")]
fn wrong(code: &str) -> String {
    let mut digits = code.chars();
    let replaced = if digits.next() == Some('0') { '1' } else { '0' };
    format!("{replaced}{}", digits.as_str())
}

/// The live row of `purpose` and `subject` at the store's clock (unconsumed, unexpired, with an
/// attempt left), read outside any transaction.
async fn live_row(
    store: &VerificationTokenStore,
    purpose: &VerificationPurpose,
    subject: &VerificationSubject,
) -> Option<token::Model> {
    let row = token::Entity::find()
        .filter(super::key(subject, purpose))
        .one(&store.db)
        .await
        .expect("the row")?;
    let now = store
        .clock
        .now_unlocked(WaitBound::NoLock)
        .expect("the clock");
    live(&row, now).then_some(row)
}

/// The secret of the link `record` consumed: the same issue gives the same secret.
fn secret_of(store: &VerificationTokenStore, record: &VerificationRecord) -> String {
    LinkSecret::derive(
        &store.link_key,
        &record.purpose,
        &record.subject,
        &record.issue_id,
    )
    .expose()
    .to_owned()
}

/// The attempts left of `subject`'s live code.
#[cfg(feature = "mfa")]
async fn attempts_left(
    store: &VerificationTokenStore,
    subject: &VerificationSubject,
) -> Option<u8> {
    live_row(store, &EMAIL_CODE, subject)
        .await
        .map(|row| u8::try_from(row.attempts_left).expect("attempts"))
}

/// Every text column of every row, for checks that a secret is stored nowhere.
async fn stored_text(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT subject, purpose, kind, token_hash, target, binding, issue_id FROM {TABLE}"
        ),
    ))
    .await
    .expect("select")
    .iter()
    .flat_map(|row| {
        (0..7).filter_map(|index| row.try_get_by_index::<Option<String>>(index).expect("text"))
    })
    .collect()
}

/// The stored `token_hash` of one purpose and subject.
#[cfg(feature = "mfa")]
async fn stored_hash(
    db: &DatabaseConnection,
    subject: &VerificationSubject,
    purpose: &VerificationPurpose,
) -> String {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT token_hash FROM {TABLE} WHERE subject = '{}' AND purpose = '{}'",
            subject.as_str(),
            purpose.as_str()
        ),
    ))
    .await
    .expect("select")
    .expect("a row")
    .try_get_by_index::<String>(0)
    .expect("hash")
}

async fn row_count(db: &DatabaseConnection) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {TABLE}"),
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index::<i64>(0)
    .expect("count")
}

async fn has_table(db: &DatabaseConnection) -> bool {
    SchemaManager::new(db)
        .has_table(TABLE)
        .await
        .expect("table check")
}

// --- Startup contract ---------------------------------------------------------------------------

// --- Issue --------------------------------------------------------------------------------------

// --- Expiry and attempts ------------------------------------------------------------------------

// --- Concurrency --------------------------------------------------------------------------------

// --- Cleanup ------------------------------------------------------------------------------------

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_set_makes_the_store_ready(backend).await;
    links_are_single_use_and_never_stored(backend).await;
    #[cfg(feature = "mfa")]
    codes_are_keyed_and_single_use(backend).await;
    issuing_again_supersedes(backend).await;
    a_consumed_token_is_issued_again(backend).await;
    // Before the half-life test: its repeat with an equal lifetime would otherwise be the first
    // check a repeat that extends its expiry meets.
    a_repeat_only_ever_shortens_the_expiry(backend).await;
    a_live_link_is_mailed_again_until_half_its_lifetime(backend).await;
    a_changed_target_issues_a_new_link(backend).await;
    a_key_change_issues_a_new_link(backend).await;
    a_dead_link_is_never_mailed_again(backend).await;
    a_stale_plan_mails_the_link_on_the_row(backend).await;
    purpose_and_subject_bind_tokens(backend).await;
    account_subjects_need_their_account_held(backend).await;
    tokens_expire_exactly_at_expires_at(backend).await;
    tokens_expire_at_the_microsecond_and_survive_a_backward_step(backend).await;
    the_lifetime_cap_bounds_the_expiry(backend).await;
    #[cfg(feature = "mfa")]
    codes_count_attempts(backend).await;
    concurrent_consumers_have_one_winner(backend).await;
    concurrent_issues_all_complete(backend).await;
    // D1, the clock read after the lock wait, runs on PostgreSQL and MySQL only (see
    // `the_clock_is_read_after_the_lock`): on SQLite the order is structural.
    a_consumer_holds_the_row_against_a_re_issue(backend).await;
    a_re_issue_fences_a_waiting_consumer(backend).await;
    revocation_removes_tokens(backend).await;
    delete_expired_honours_the_limit(backend).await;
    delete_expired_spares_a_re_issue_from_a_lagging_clock(backend).await;
    database_errors_hide_driver_text(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_verification() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_verification() {
    contract(Backend::Postgres).await;
    the_clock_is_read_after_the_lock(Backend::Postgres).await;
    concurrent_resends_share_one_link(Backend::Postgres).await;
    an_account_deletion_holds_no_other_accounts_tokens(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_verification() {
    contract(Backend::MySql).await;
    the_clock_is_read_after_the_lock(Backend::MySql).await;
    concurrent_resends_share_one_link(Backend::MySql).await;
    an_account_deletion_holds_no_other_accounts_tokens(Backend::MySql).await;
}

// The schema snapshots of every auth table are checked in `src/external/store/migrations/tests.rs`
// (it needs every set compiled: `external`, `mfa`, `migrations`).

mod cleanup;
mod concurrency;
#[cfg(feature = "mfa")]
mod events;
mod expiry;
mod issuing;
mod remailing;

#[cfg(feature = "database-container-tests")]
use cleanup::an_account_deletion_holds_no_other_accounts_tokens;
use cleanup::{
    database_errors_hide_driver_text, delete_expired_honours_the_limit,
    delete_expired_spares_a_re_issue_from_a_lagging_clock, revocation_removes_tokens,
};
#[cfg(feature = "database-container-tests")]
use concurrency::the_clock_is_read_after_the_lock;
use concurrency::{
    a_consumer_holds_the_row_against_a_re_issue, a_re_issue_fences_a_waiting_consumer,
    concurrent_consumers_have_one_winner, concurrent_issues_all_complete,
};
#[cfg(feature = "mfa")]
use expiry::codes_count_attempts;
use expiry::{
    account_subjects_need_their_account_held, the_lifetime_cap_bounds_the_expiry,
    tokens_expire_at_the_microsecond_and_survive_a_backward_step,
    tokens_expire_exactly_at_expires_at,
};
#[cfg(feature = "mfa")]
use issuing::codes_are_keyed_and_single_use;
use issuing::{
    a_consumed_token_is_issued_again, issuing_again_supersedes,
    links_are_single_use_and_never_stored, purpose_and_subject_bind_tokens,
    the_set_makes_the_store_ready,
};
#[cfg(feature = "database-container-tests")]
use remailing::concurrent_resends_share_one_link;
use remailing::{
    a_changed_target_issues_a_new_link, a_dead_link_is_never_mailed_again,
    a_key_change_issues_a_new_link, a_live_link_is_mailed_again_until_half_its_lifetime,
    a_repeat_only_ever_shortens_the_expiry, a_stale_plan_mails_the_link_on_the_row,
};
