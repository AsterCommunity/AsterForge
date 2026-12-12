//! The MFA tables through the public API, on every backend (`SQLite` always; `PostgreSQL` and
//! `MySQL` with `database-container-tests`). Tables are created only by the MFA domain's
//! migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the MFA set makes the store ready; without it the store refuses to
//!   connect naming both tables and creates nothing; the MFA domain and the auth domain extend
//!   together, and dropping either from the build is refused as unknown history.
//! - **TOTP**: the window edges (±1 step accepted, ±2 rejected), replay at the same and earlier
//!   steps, enrolment expiry at exactly 300 s, re-enrolment, account and slot binding, key
//!   rotation, one winner under concurrency, adoption of a product's secret.
//! - **Recovery codes**: single use, per account, replacement and count bounds, one winner under
//!   concurrency.
//! - **Budget**: an exhausted budget answers without touching the store, refills, keeps scopes
//!   apart, and a full bucket map is "not admitted".

use aster_forge_auth::cookies::{CookieHeaders, CookieTransport};
use aster_forge_db::ExecuteSql as _;
mod account_support;
mod database_support;
mod no_email_codes_support;

use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use account_support::{hold, seed_accounts};
use aster_forge_auth::AuthTxn;
use aster_forge_auth::accounts::ACCOUNTS_DOMAIN;
use aster_forge_auth::accounts::AccountStore;
use aster_forge_auth::mfa::MFA_DOMAIN;
use aster_forge_auth::mfa::{
    ImportedTotp, MfaField, MfaFieldProblem, MfaRemoval, MfaSecretKeys, MfaStatus, MfaStore,
    MfaStoreError, RecoveryCodeCount, SecondFactorBudget, SecondFactorBudgetError,
    SecondFactorOutcome, TOTP_ENROLLMENT_TTL, TotpEnrollment, TotpImport, TotpImportError,
    TotpImportOutcome, TotpImportProblem, TotpImportSecret, TotpStep,
};
use aster_forge_auth::sign_in::{
    FirstFactor, PasskeyVerification, SecondFactorInput, SignInDecision, SignInLock,
};
use aster_forge_auth::stage::{Mfa, NoAccount, Open};
use aster_forge_auth::{ACCOUNTS_TABLE, AccountId, AuthConnection};
use aster_forge_cache::{
    CacheBackend, CacheMetrics, GcraFallback, GcraLimitConfig, GcraLimiter, MemoryCache,
    RedisEvictionPolicy,
};
use aster_forge_crypto::MasterKey;
use aster_forge_db::schema::{ForgeReady, ForgeStore, SchemaGap, TableSpec};
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::clock::LockAwareClock;
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{
    CreateForgeTable, ForgeMigrationSet, ForgeMigrations, ForgeMigrationsAssemblyError,
    ForgeMigrationsError, ForgeTableName, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{LATEST_STORABLE, ManualClock, TimeSource, TimestampProblem};
use chrono::{DateTime, Utc};
use database_support::{Backend, NoProduct, independent_connections, lock};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TOTP_TABLE: &str = "aster_forge_auth_totp_factors";
const RECOVERY_TABLE: &str = "aster_forge_auth_recovery_codes";
/// 2027-01-15T08:00:00Z, the start of a TOTP step.
const T0: i64 = 1_800_000_000;
const STEP: i64 = 30;

// --- Clocks, budgets, codes -----------------------------------------------------------------------

/// A clock set by hand in whole Unix seconds, over utils' `ManualClock` (#219): the one `Clock`
/// the MFA store and the budget's limiter both read. The tests count TOTP steps in seconds.
struct TestClock(ManualClock);

impl TestClock {
    fn at(seconds: i64) -> Arc<Self> {
        Arc::new(Self(ManualClock::new(unix(seconds))))
    }

    fn set(&self, seconds: i64) {
        self.0.set(unix(seconds));
    }

    fn advance(&self, seconds: i64) {
        self.0.advance(chrono::TimeDelta::seconds(seconds));
    }

    /// The reading in whole Unix seconds.
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reads the time it set on its own time source"
    )]
    fn now(&self) -> i64 {
        TimeSource::now(&self.0).timestamp()
    }
}

impl TimeSource for TestClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test time source that delegates to ManualClock"
    )]
    fn now(&self) -> DateTime<Utc> {
        TimeSource::now(&self.0)
    }
}

fn unix(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

/// A budget of `burst` attempts, then one every `seconds`, on a memory cache whose limiter reads
/// `clock`.
async fn budget_on(
    cache: Arc<dyn CacheBackend>,
    clock: &Arc<TestClock>,
    burst: u32,
    seconds: u64,
    scope: &'static str,
) -> SecondFactorBudget {
    let limiter = GcraLimiter::new(cache, RedisEvictionPolicy::RequireNoEviction, clock.clone())
        .await
        .expect("memory passes the GCRA checks");
    SecondFactorBudget::new(
        limiter,
        GcraLimitConfig::new(
            NonZeroU64::new(seconds).expect("seconds"),
            NonZeroU32::new(burst).expect("burst"),
        )
        .expect("limit"),
        ReverseDns::new(scope),
        GcraFallback::Local,
    )
}

fn memory() -> Arc<dyn CacheBackend> {
    Arc::new(MemoryCache::new(60, CacheMetrics::disabled()))
}

/// A budget no scenario exhausts.
async fn ample() -> SecondFactorBudget {
    budget_on(
        memory(),
        &TestClock::at(T0),
        1_000,
        1,
        "com.example.test.mfa-ample",
    )
    .await
}

/// The RFC 6238 code of the base32 `secret` at `unix`.
fn code_at(secret: &str, unix: i64) -> String {
    let key = data_encoding::BASE32_NOPAD
        .decode(secret.as_bytes())
        .expect("base32");
    raw_code_at(&key, unix)
}

fn raw_code_at(key: &[u8], unix: i64) -> String {
    let step: u64 = (unix / STEP).try_into().expect("after 1970");
    let tag = aster_forge_crypto::hmac_sign(
        aster_forge_crypto::HmacAlgorithm::Sha1,
        key,
        &step.to_be_bytes(),
    )
    .expect("key");
    let digest = tag.as_bytes();
    let offset = usize::from(digest[19] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[offset] & 0x7f,
        digest[offset + 1],
        digest[offset + 2],
        digest[offset + 3],
    ]);
    format!("{:06}", binary % 1_000_000)
}

/// A fixed secret (RFC 6238's SHA-1 key), so codes and their collisions are known in advance.
const FIXED: &[u8] = b"12345678901234567890";

/// A code that no step of `key`'s window at `unix` (±1 step, and ±2 for good measure) produces:
/// certainly wrong, whatever the secret.
fn wrong_code(key: &[u8], unix: i64) -> String {
    let window: Vec<String> = (-2..=2)
        .map(|offset| raw_code_at(key, unix + offset * STEP))
        .collect();
    (0_u32..6)
        .map(|candidate| format!("{candidate:06}"))
        .find(|candidate| !window.contains(candidate))
        .expect("a code outside five")
}

fn secret_bytes(base32: &str) -> Vec<u8> {
    data_encoding::BASE32_NOPAD
        .decode(base32.as_bytes())
        .expect("base32")
}

fn keys() -> MfaSecretKeys {
    MfaSecretKeys::new(MasterKey::generate())
}

const ALICE: AccountId = AccountId::new(7);
const BOB: AccountId = AccountId::new(8);

/// The product startup with the MFA domain extended, and the tables of the account flows it
/// implies (the second-factor step asks them about email codes), its stores reading `clock`.
async fn migrate_mfa(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        no_email_codes_support::with_flow_tables(
            ForgeMigrations::new()
                .extend(aster_forge_auth::accounts::migrations())
                .extend(aster_forge_auth::mfa::migrations()),
        ),
        &lock(),
        aster_forge_db::clock::Clock::new(clock),
    )
    .await
}

// --- Transactions ---------------------------------------------------------------------------------

/// Runs one MFA operation in its own auth transaction, as a product's request does: the account
/// is locked first, through `stores`' account store. `Ok` commits, an error rolls back and is
/// returned unchanged. A begin or commit failure arrives as `MfaStoreError::Database`.
macro_rules! in_txn {
    ($stores:expr, $db:expr, $account:expr, |$auth:ident| $body:expr) => {{
        with_transaction(&AuthConnection::new($db), async |auth| {
            let held = hold(&$stores.accounts, auth, $account)
                .await
                .advance::<Mfa>();
            let $auth = held.auth();
            $body.await
        })
        .await
    }};
}

/// Runs one enrolment entry (`stage_totp_in`, `confirm_totp_in`, `replace_recovery_codes_in`)
/// like [`in_txn!`], on the account's lock as a product holds it: the entry moves to the MFA stage
/// itself (#704). Evaluates to its answer (`confirm_totp_in` also hands the lock back: its
/// callers keep only the outcome).
macro_rules! enrol {
    ($stores:expr, $db:expr, $account:expr, |$held:ident| $body:expr) => {{
        with_transaction(&AuthConnection::new($db), async |auth| {
            let $held = hold(&$stores.accounts, auth, $account).await;
            $body.await
        })
        .await
    }};
}

/// A probe for "an error writes nothing": runs one enrolment entry like [`enrol!`] but commits
/// whatever it answered, so anything the store wrote before failing would stay and the caller's
/// read afterwards would see it. Evaluates to the entry's answer.
macro_rules! enrol_committed {
    ($stores:expr, $db:expr, $account:expr, |$held:ident| $body:expr) => {{
        with_transaction(&AuthConnection::new($db), async |auth| {
            let $held = hold(&$stores.accounts, auth, $account).await;
            Ok::<_, aster_forge_db::DbError>($body.await)
        })
        .await
        .expect("commit")
    }};
}

/// Imports [`FIXED`] as `account`'s active secret: an enrolled account whose codes are known.
async fn adopt_fixed(db: &DatabaseConnection, store: &Stores, account: AccountId) {
    let enabled = chrono::DateTime::from_timestamp(T0, 0).expect("time");
    assert_eq!(
        import(db, store, vec![imported(account, FIXED, enabled, None)])
            .await
            .expect("import"),
        TotpImportOutcome::Imported { factors: 1 }
    );
}

/// One factor to import: `secret` for `account`.
fn imported(
    account: AccountId,
    secret: &[u8],
    enabled_at: DateTime<Utc>,
    last_used_step: Option<TotpStep>,
) -> ImportedTotp {
    ImportedTotp::new(
        account,
        TotpImportSecret::new(secret.to_vec()),
        enabled_at,
        last_used_step,
    )
}

/// The product's TOTP import of `records`, as its migration runs it.
async fn import(
    db: &DatabaseConnection,
    store: &Stores,
    records: Vec<ImportedTotp>,
) -> Result<TotpImportOutcome, TotpImportError> {
    store.import.run(&SchemaManager::new(db), records).await
}

async fn stage(db: &DatabaseConnection, store: &Stores, account: AccountId) -> TotpEnrollment {
    enrol!(store, db, account, |held| store
        .stage_totp_in(held, "Aster", "alice"))
    .expect("stage")
}

async fn confirm(
    db: &DatabaseConnection,
    store: &Stores,
    account: AccountId,
    budget: &SecondFactorBudget,
    code: &str,
) -> SecondFactorOutcome {
    enrol!(store, db, account, |held| async {
        let (_held, outcome) = store.confirm_totp_in(held, budget, code).await?;
        Ok::<_, MfaStoreError>(outcome)
    })
    .expect("confirm")
}

/// The first factor the checks below start from: a passkey with presence only, one factor, so
/// the second-factor step checks the code. Read before the check's transaction.
async fn one_factor(db: &DatabaseConnection, store: &Stores, account: AccountId) -> FirstFactor {
    let account = store
        .accounts
        .find_in(db, account)
        .await
        .expect("find")
        .expect("seeded");
    FirstFactor::passkey(&account, PasskeyVerification::PresenceOnly)
}

/// A second factor checked as products check one, in `auth`'s transaction: `first` locks its
/// account, then `MfaStore::second_factor_in` checks `input`. The step's decision as the check's
/// outcome (completed is accepted).
async fn check_in(
    store: &Stores,
    auth: AuthTxn<'_, Open, NoAccount>,
    first: &FirstFactor,
    budget: &SecondFactorBudget,
    input: SecondFactorInput<'_>,
) -> Result<SecondFactorOutcome, MfaStoreError> {
    let SignInLock::Pending(pending) = store
        .accounts
        .lock_first_factor(auth, first)
        .await
        .expect("lock")
    else {
        panic!("the account may sign in");
    };
    Ok(
        match store
            .step(
                pending.advance::<aster_forge_auth::stage::Flow>(),
                input,
                budget,
            )
            .await?
        {
            SignInDecision::Completed(_) => SecondFactorOutcome::Accepted,
            SignInDecision::Rejected => SecondFactorOutcome::Rejected,
            SignInDecision::Limited { retry_after } => SecondFactorOutcome::Limited { retry_after },
            other => panic!("a code was given: {}", other.as_str()),
        },
    )
}

/// [`check_in`] in a transaction of its own, committed whatever it answered.
async fn check(
    db: &DatabaseConnection,
    store: &Stores,
    account: AccountId,
    budget: &SecondFactorBudget,
    input: SecondFactorInput<'_>,
) -> Result<SecondFactorOutcome, MfaStoreError> {
    let first = one_factor(db, store, account).await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        check_in(store, auth, &first, budget, input).await
    })
    .await
}

async fn verify(
    db: &DatabaseConnection,
    store: &Stores,
    account: AccountId,
    budget: &SecondFactorBudget,
    code: &str,
) -> SecondFactorOutcome {
    check(db, store, account, budget, SecondFactorInput::Totp(code))
        .await
        .expect("verify")
}

async fn use_code(
    db: &DatabaseConnection,
    store: &Stores,
    account: AccountId,
    budget: &SecondFactorBudget,
    code: &str,
) -> SecondFactorOutcome {
    check(
        db,
        store,
        account,
        budget,
        SecondFactorInput::RecoveryCode(code),
    )
    .await
    .expect("use recovery code")
}

/// Why a racing check gave no outcome: the store's error, or the transaction's.
#[derive(Debug, thiserror::Error)]
enum RaceError {
    #[error("store")]
    Store(MfaStoreError),
    #[error("transaction")]
    Transaction(#[from] aster_forge_db::DbError),
}

impl RaceError {
    /// The database's classification of the failure, if it came from the database.
    fn database_error_kind(&self) -> Option<aster_forge_db::DatabaseErrorKind> {
        match self {
            Self::Store(MfaStoreError::Database(error)) | Self::Transaction(error) => {
                error.database_error_kind()
            }
            Self::Store(_) => None,
        }
    }
}

/// The factor a racing check submits its code as: `SecondFactorInput::Totp` or
/// `SecondFactorInput::RecoveryCode`.
type Factor = fn(&str) -> SecondFactorInput<'_>;

/// One racing check in its own transaction on its own connection: the outcome (committed), or
/// the structured error of any step (rolled back).
async fn race(
    db: DatabaseConnection,
    store: Stores,
    budget: Arc<SecondFactorBudget>,
    code: String,
    factor: Factor,
) -> Result<SecondFactorOutcome, RaceError> {
    let first = one_factor(&db, &store, ALICE).await;
    let input = factor(&code);
    with_transaction(&AuthConnection::new(&db), async |auth| {
        check_in(&store, auth, &first, &budget, input)
            .await
            .map_err(RaceError::Store)
    })
    .await
}

/// Runs eight racing checks of one code, each on its own connection after a barrier, and
/// asserts the outcome: exactly one consumption. It does not show which mechanism provides it.
/// The store's guarantee is the conditional update: a TOTP code is spent by `UPDATE … WHERE
/// last_used_step IS NULL OR last_used_step < step`, a recovery code by `UPDATE … WHERE used_at IS NULL`, and only the
/// update that changed a row is `Accepted`. The MFA row lock orders the checks of one account but
/// is not what makes the consumption single. This race does not prove the conditional update
/// either: the barrier only lines up the starts, and the row lock serializes the checks, so a
/// store that read the marker under the lock and then wrote unconditionally could also have one
/// winner here. On `PostgreSQL` and `MySQL` every other check is `Rejected`. On `SQLite` the
/// connections really contend and the run asserts exactly one `Accepted` while every other check
/// is `Rejected` or fails as busy (a loser waiting for the writer lock past its timeout, or on a
/// stale snapshot); the writer lock serializes the checks, which is not the replay guarantee
/// either.
async fn exactly_one_winner(
    database: &TestDatabase,
    db: &DatabaseConnection,
    store: &Stores,
    code: &str,
    factor: Factor,
) {
    let budget = Arc::new(ample().await);
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let connections = independent_connections(database, 8).await;
    let tasks: Vec<_> = connections
        .into_iter()
        .map(|db| {
            let (store, budget, barrier, code) = (
                store.clone(),
                budget.clone(),
                barrier.clone(),
                code.to_owned(),
            );
            tokio::spawn(async move {
                barrier.wait().await;
                let result = race(db.clone(), store, budget, code, factor).await;
                db.close().await.expect("close");
                result
            })
        })
        .collect();
    let mut accepted = 0;
    for task in tasks {
        match task.await.expect("task") {
            Ok(SecondFactorOutcome::Accepted) => accepted += 1,
            Ok(SecondFactorOutcome::Rejected) => {}
            Ok(other) => panic!("unexpected {other:?}"),
            // Only SQLite's writer lock may fail a contender, and only as busy
            // (`SQLITE_BUSY`, `SQLITE_BUSY_SNAPSHOT`), read from the structured kind.
            Err(error) => assert!(
                db.get_database_backend() == DatabaseBackend::Sqlite
                    && error.database_error_kind()
                        == Some(aster_forge_db::DatabaseErrorKind::LockTimeout),
                "only a busy SQLite contender may fail: {error:?}"
            ),
        }
    }
    assert_eq!(accepted, 1, "exactly one winner");
}

/// Stages and confirms a secret for `account` at the clock's time; returns the base32 secret.
async fn enrol(
    db: &DatabaseConnection,
    store: &Stores,
    account: AccountId,
    clock: &TestClock,
) -> String {
    let enrollment = stage(db, store, account).await;
    let secret = enrollment.secret_base32().to_owned();
    let code = code_at(&secret, clock.now());
    assert_eq!(
        confirm(db, store, account, &ample().await, &code).await,
        SecondFactorOutcome::Accepted
    );
    secret
}

/// The MFA store, and the account store a transaction locks its account with.
#[derive(Clone)]
struct Stores {
    mfa: MfaStore,
    /// The test product's account flows: its second-factor step asks them whether email codes
    /// are a second factor of the account (never, here), as a product's does.
    flows: Arc<aster_forge_auth::flows::AccountFlows<no_email_codes_support::NoEmailCodes>>,
    accounts: AccountStore,
    /// The product's TOTP import, sealing with the MFA store's keys.
    import: TotpImport,
    /// For finding pending sign-ins before the transaction that continues them.
    sessions: aster_forge_auth::sessions::Sessions,
}

impl Stores {
    /// The second-factor step of `pending`, as a product runs it.
    async fn step<
        't,
        S: aster_forge_auth::Precedes<aster_forge_auth::stage::Mfa>,
        P: aster_forge_auth::sign_in::SignInPurpose,
    >(
        &self,
        pending: aster_forge_auth::sign_in::PendingSignIn<'t, S, P>,
        input: P::Input<'_>,
        budget: &SecondFactorBudget,
    ) -> Result<SignInDecision<'t, P>, MfaStoreError> {
        no_email_codes_support::second_factor_in(&self.flows, &self.mfa, pending, input, budget)
            .await
    }
}

impl std::ops::Deref for Stores {
    type Target = MfaStore;

    fn deref(&self) -> &MfaStore {
        &self.mfa
    }
}

/// Every account id the scenarios name.
const ACCOUNTS: [AccountId; 8] = [
    ALICE,
    BOB,
    AccountId::new(9),
    AccountId::new(10),
    AccountId::new(11),
    AccountId::new(12),
    AccountId::new(13),
    AccountId::new(70),
];

/// The stores over a migrated database with the scenarios' accounts, the MFA store reading
/// `clock` (each call migrates again, which finds nothing to run, so a test can have stores on
/// several clocks). The account store reads the system clock: the scenarios set `clock` to the
/// edges of the stored range, which only the MFA store's reading is about.
async fn ready_store(db: &DatabaseConnection, clock: Arc<dyn TimeSource>) -> Stores {
    let ready = migrate_mfa(db, clock.clone()).await.expect("migrate");
    seed_accounts(db, &ACCOUNTS).await;
    let system = migrate_mfa(db, Arc::new(aster_forge_utils::time::SystemClock))
        .await
        .expect("migrate");
    let keys = keys();
    Stores {
        mfa: MfaStore::connect(&ready, keys.clone()).expect("store"),
        flows: flows_on(db, clock.clone(), keys.clone()).await,
        accounts: AccountStore::connect(&system, ()).expect("account store"),
        import: TotpImport::new(keys, aster_forge_db::clock::Clock::new(clock)),
        sessions: pending::sessions_on(&system, Arc::new(aster_forge_utils::time::SystemClock))
            .await,
    }
}

/// The test product's account flows over `db`, with the tables their stores need migrated.
async fn flows_on(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
    keys: MfaSecretKeys,
) -> Arc<aster_forge_auth::flows::AccountFlows<no_email_codes_support::NoEmailCodes>> {
    let ready = migrate_mfa(db, clock.clone())
        .await
        .expect("migrate the flows' tables");
    Arc::new(no_email_codes_support::flows(&ready, db, keys, &MasterKey::generate(), clock).await)
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

/// A single string or integer column of one row, by raw SQL (the entities are crate-private).
async fn scalar<T: sea_orm::TryGetable>(db: &DatabaseConnection, sql: &str) -> Option<T> {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        sql.to_owned(),
    ))
    .await
    .expect("query")
    .map(|row| row.try_get_by_index::<T>(0).expect("value"))
}

async fn envelope_of(db: &DatabaseConnection, account: AccountId) -> String {
    scalar::<String>(
        db,
        &format!("SELECT secret_envelope FROM {TOTP_TABLE} WHERE account_id = {account}"),
    )
    .await
    .expect("a factor row")
}

/// `account`'s recovery-code rows as (hash, used), in hash order.
async fn recovery_rows(db: &DatabaseConnection, account: AccountId) -> Vec<(String, bool)> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT code_hash, CASE WHEN used_at IS NULL THEN 0 ELSE 1 END \
             FROM {RECOVERY_TABLE} WHERE account_id = {account} ORDER BY code_hash"
        ),
    ))
    .await
    .expect("rows")
    .into_iter()
    .map(|row| {
        let hash: String = row.try_get_by_index(0).expect("hash");
        let used: i32 = row.try_get_by_index(1).expect("used");
        (hash, used != 0)
    })
    .collect()
}

/// The rows `table` holds for `account`.
async fn count_rows(db: &DatabaseConnection, table: &str, account: AccountId) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {table} WHERE account_id = {account}"),
    ))
    .await
    .expect("count")
    .expect("one row")
    .try_get_by_index(0)
    .expect("count")
}

async fn execute(db: &DatabaseConnection, sql: &str) {
    db.execute_sql(sql).await.expect("statement");
}

fn placeholder(backend: DatabaseBackend, index: usize) -> String {
    match backend {
        DatabaseBackend::Postgres => format!("${index}"),
        _ => "?".to_owned(),
    }
}

// --- Startup contract ------------------------------------------------------------------------------

// --- TOTP ------------------------------------------------------------------------------------------

// --- Recovery codes ----------------------------------------------------------------------------------

// --- Budget ----------------------------------------------------------------------------------------------

// --- Backends ----------------------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_mfa_set_makes_the_store_ready(backend).await;
    without_the_mfa_domain_the_store_names_both_tables(backend).await;
    the_auth_and_mfa_domains_extend_together(backend).await;
    the_factor_tables_reference_accounts(backend).await;
    mfa_without_accounts_is_refused(backend).await;
    totp_window_edges_and_replay(backend).await;
    shared_digits_are_not_accepted_again_when_the_window_moves(backend).await;
    enrolment_expires_exactly_at_300_seconds(backend).await;
    re_enrolment_replaces_the_secret_only_when_confirmed(backend).await;
    a_confirmation_and_new_recovery_codes_share_a_transaction(backend).await;
    secrets_are_bound_to_their_account_and_slot(backend).await;
    key_rotation_reseals_on_acceptance(backend).await;
    concurrent_verifications_of_one_code_have_one_winner(backend).await;
    the_import_judges_every_record_before_writing(backend).await;
    a_product_secret_is_imported(backend).await;
    no_secret_leaves_the_import(backend).await;
    drive_factors_are_imported_from_its_tables(backend).await;
    an_imported_secret_keeps_the_product_replay_state(backend).await;
    invalid_labels_write_nothing(backend).await;
    timestamps_stay_in_the_stored_range(backend).await;
    recovery_codes_are_single_use_and_per_account(backend).await;
    recovery_code_counts_are_1_to_32(backend).await;
    concurrent_recovery_code_use_has_one_winner(backend).await;
    deleting_an_account_removes_its_factors_only(backend).await;
    recovery_codes_alone_are_no_totp_factor(backend).await;
    a_rolled_back_check_spends_nothing(backend).await;
    auth_transactions_commit_or_roll_back(backend).await;
    an_exhausted_budget_never_touches_the_store(backend).await;
    a_full_budget_map_is_not_admitted(backend).await;
    a_failed_write_rolls_back_its_earlier_writes(backend).await;
    each_budget_fallback_applies_while_redis_is_down(backend).await;
    // D1, the clock read after the lock wait, runs on PostgreSQL and MySQL only (see
    // `confirmation_reads_the_clock_after_the_lock_wait`): on SQLite the order is structural.
    compared_columns_are_byte_exact(backend).await;
    the_spent_step_is_bound_to_the_secret_read(backend).await;
    a_totp_account_needs_its_second_factor(backend).await;
    without_totp_a_first_factor_signs_in_alone(backend).await;
    the_step_keeps_the_budget_and_the_version(backend).await;
    a_dropped_pending_sign_in_completes_nothing(backend).await;
    a_pending_sign_in_completes_once(backend).await;
    a_continued_sign_in_whose_totp_is_gone_starts_over(backend).await;
    a_pending_sign_in_ends_with_the_sessions_and_at_its_expiry(backend).await;
    an_account_keeps_its_newest_pending_sign_ins(backend).await;
    the_newest_pending_cookie_is_checked_first(backend).await;
    // After the cap's own test, so a cap mutant fails there first.
    a_row_gone_after_the_lookup_signs_nobody_in(backend).await;
    the_cleanup_deletes_expired_pending_sign_ins(backend).await;
    no_second_factors_is_refused_with_the_mfa_tables(backend).await;
    reverify_takes_the_code_on_a_totp_account(backend).await;
    reverify_without_totp_takes_a_first_factor(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_mfa() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_mfa() {
    contract(Backend::Postgres).await;
    confirmation_reads_the_clock_after_the_lock_wait(Backend::Postgres).await;
    a_first_enrolment_reads_the_clock_after_its_insert(Backend::Postgres).await;
    a_replacement_holds_no_other_accounts_codes(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_mfa() {
    contract(Backend::MySql).await;
    confirmation_reads_the_clock_after_the_lock_wait(Backend::MySql).await;
    a_first_enrolment_reads_the_clock_after_its_insert(Backend::MySql).await;
    a_replacement_holds_no_other_accounts_codes(Backend::MySql).await;
}

#[path = "mfa/adoption.rs"]
mod adoption;
#[path = "mfa/budget.rs"]
mod budget;
#[path = "mfa/locking.rs"]
mod locking;
#[path = "mfa/pending.rs"]
mod pending;
#[path = "mfa/recovery.rs"]
mod recovery;
#[path = "mfa/schema.rs"]
mod schema;
#[path = "mfa/sign_in.rs"]
mod sign_in;
#[path = "mfa/totp.rs"]
mod totp;
#[path = "mfa/totp_import.rs"]
mod totp_import;

use adoption::{
    a_product_secret_is_imported, an_imported_secret_keeps_the_product_replay_state,
    invalid_labels_write_nothing, timestamps_stay_in_the_stored_range,
};
use budget::{
    a_failed_write_rolls_back_its_earlier_writes, a_full_budget_map_is_not_admitted,
    an_exhausted_budget_never_touches_the_store, each_budget_fallback_applies_while_redis_is_down,
};
#[cfg(feature = "database-container-tests")]
use locking::{
    a_first_enrolment_reads_the_clock_after_its_insert,
    confirmation_reads_the_clock_after_the_lock_wait,
};
use locking::{
    compared_columns_are_byte_exact, recovery_codes_alone_are_no_totp_factor,
    the_spent_step_is_bound_to_the_secret_read,
};
use pending::{
    a_continued_sign_in_whose_totp_is_gone_starts_over, a_pending_sign_in_completes_once,
    a_pending_sign_in_ends_with_the_sessions_and_at_its_expiry,
    a_row_gone_after_the_lookup_signs_nobody_in, an_account_keeps_its_newest_pending_sign_ins,
    the_cleanup_deletes_expired_pending_sign_ins, the_newest_pending_cookie_is_checked_first,
};
#[cfg(feature = "database-container-tests")]
use recovery::a_replacement_holds_no_other_accounts_codes;
use recovery::{
    a_rolled_back_check_spends_nothing, auth_transactions_commit_or_roll_back,
    concurrent_recovery_code_use_has_one_winner, deleting_an_account_removes_its_factors_only,
    recovery_code_counts_are_1_to_32, recovery_codes_are_single_use_and_per_account,
};
use schema::{
    mfa_without_accounts_is_refused, the_auth_and_mfa_domains_extend_together,
    the_factor_tables_reference_accounts, the_mfa_set_makes_the_store_ready,
    without_the_mfa_domain_the_store_names_both_tables,
};
use sign_in::{
    a_dropped_pending_sign_in_completes_nothing, a_totp_account_needs_its_second_factor,
    no_second_factors_is_refused_with_the_mfa_tables, reverify_takes_the_code_on_a_totp_account,
    reverify_without_totp_takes_a_first_factor, the_step_keeps_the_budget_and_the_version,
    without_totp_a_first_factor_signs_in_alone,
};
use totp::{
    a_confirmation_and_new_recovery_codes_share_a_transaction,
    concurrent_verifications_of_one_code_have_one_winner, enrolment_expires_exactly_at_300_seconds,
    key_rotation_reseals_on_acceptance, re_enrolment_replaces_the_secret_only_when_confirmed,
    secrets_are_bound_to_their_account_and_slot,
    shared_digits_are_not_accepted_again_when_the_window_moves, totp_window_edges_and_replay,
};
use totp_import::{
    drive_factors_are_imported_from_its_tables, no_secret_leaves_the_import,
    the_import_judges_every_record_before_writing,
};

/// The pending sign-in token `cookie` carries, as the browser keeps it.
fn token_of(pending: &aster_forge_auth::sessions::PendingToken) -> String {
    let set = https().render(&pending.cookie());
    let pair = set.as_str().split(';').next().unwrap_or_default();
    pair.split_once('=')
        .map(|(_, token)| token.to_owned())
        .unwrap_or_default()
}

/// The `Cookie` header a browser sends back for the pending sign-in `pending`: its cookie, named
/// and valued as Forge set it.
fn pending_header(pending: &aster_forge_auth::sessions::PendingToken) -> String {
    let set = https().render(&pending.cookie());
    set.as_str()
        .split(';')
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// Forge's own tests name their cookies with the prefix `aster-forge`, over HTTPS.
fn https() -> CookieTransport {
    use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
    let origin = TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 7)),
        OriginFields {
            scheme: Scheme::Https,
            host: Some("forge.example.com"),
            forwarded_proto: None,
            forwarded_host: None,
        },
    );
    CookieTransport::for_request(
        &origin,
        &aster_forge_utils::url::PublicSiteOrigins::default(),
        aster_forge_auth::cookies::CookiePrefix::new("aster-forge").expect("a token"),
    )
}
