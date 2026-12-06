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

mod database_support;

use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use aster_forge_auth::mfa::{
    MAX_RECOVERY_CODES, MfaField, MfaFieldProblem, MfaRemoval, MfaSecretKeys, MfaStatus, MfaStore,
    MfaStoreError, SecondFactorBudget, SecondFactorBudgetError, SecondFactorOutcome,
    TOTP_ENROLLMENT_TTL, TotpEnrollment, TotpStep,
};
use aster_forge_auth::stage::Mfa;
use aster_forge_auth::{AccountId, MFA_DOMAIN, with_auth_transaction};
use aster_forge_cache::{
    CacheBackend, CacheMetrics, GcraFallback, GcraLimitConfig, GcraLimiter, MemoryCache,
    RedisEvictionPolicy,
};
use aster_forge_crypto::MasterKey;
#[cfg(feature = "database-container-tests")]
use aster_forge_db::clock::LockAwareClock;
use aster_forge_db::schema::{ForgeReady, ForgeStore, ReverseDns, SchemaGap, TableSpec};
use aster_forge_db_migration::{
    CreateForgeTable, ForgeMigrationSet, ForgeMigrations, ForgeMigrationsError, ForgeTableName,
    run_product_migrations,
};
use aster_forge_utils::time::{Clock, LATEST_STORABLE, ManualClock, TimestampProblem};
use chrono::{DateTime, Utc};
use database_support::{Backend, NoProduct, TestDatabase, lock};
use hmac::{Hmac, KeyInit as _, Mac as _};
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
    fn now(&self) -> i64 {
        Clock::now(&self.0).timestamp()
    }
}

impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        Clock::now(&self.0)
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
    let limiter = GcraLimiter::new(cache, RedisEvictionPolicy::RequireNoEviction)
        .await
        .expect("memory passes the GCRA checks")
        .with_clock(clock.clone());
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
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(key).expect("key");
    let step: u64 = (unix / STEP).try_into().expect("after 1970");
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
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

/// The product startup with the MFA domain extended.
async fn migrate_mfa(db: &DatabaseConnection) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(aster_forge_auth::mfa::migrations()),
        &lock(),
    )
    .await
}

// --- Transactions ---------------------------------------------------------------------------------

/// Runs one MFA operation in its own `with_auth_transaction` call, as a product's request does
/// (the product's account lock is omitted: Forge has no account table): `Ok` commits, an error
/// rolls back and is returned unchanged. A begin or commit failure arrives as
/// `MfaStoreError::Database`.
macro_rules! in_txn {
    ($db:expr, $account:expr, |$auth:ident| $body:expr) => {{
        with_auth_transaction($db, async |auth| {
            let $auth = auth.account_locked($account).advance::<Mfa>();
            $body.await
        })
        .await
    }};
}

/// A probe for "an error writes nothing": runs one MFA operation like [`in_txn!`] but commits
/// whatever it answered, so anything the store wrote before failing would stay and the caller's
/// read afterwards would see it. Evaluates to the operation's result.
macro_rules! committed {
    ($db:expr, $account:expr, |$auth:ident| $body:expr) => {{
        with_auth_transaction($db, async |auth| {
            let $auth = auth.account_locked($account).advance::<Mfa>();
            Ok::<_, aster_forge_db::DbError>($body.await)
        })
        .await
        .expect("commit")
    }};
}

/// Adopts [`FIXED`] as `account`'s active secret: an enrolled account whose codes are known.
async fn adopt_fixed(db: &DatabaseConnection, store: &MfaStore, account: AccountId) {
    let enabled = chrono::DateTime::from_timestamp(T0, 0).expect("time");
    in_txn!(db, account, |auth| store
        .adopt_totp_secret_in(&auth, FIXED, enabled, None))
    .expect("adopt");
}

async fn stage(db: &DatabaseConnection, store: &MfaStore, account: AccountId) -> TotpEnrollment {
    in_txn!(db, account, |auth| store
        .stage_totp_in(&auth, "Aster", "alice"))
    .expect("stage")
}

async fn confirm(
    db: &DatabaseConnection,
    store: &MfaStore,
    account: AccountId,
    budget: &SecondFactorBudget,
    code: &str,
) -> SecondFactorOutcome {
    in_txn!(db, account, |auth| store
        .confirm_totp_in(&auth, budget, code))
    .expect("confirm")
}

async fn verify(
    db: &DatabaseConnection,
    store: &MfaStore,
    account: AccountId,
    budget: &SecondFactorBudget,
    code: &str,
) -> SecondFactorOutcome {
    in_txn!(db, account, |auth| store
        .verify_totp_in(&auth, budget, code))
    .expect("verify")
}

async fn use_code(
    db: &DatabaseConnection,
    store: &MfaStore,
    account: AccountId,
    budget: &SecondFactorBudget,
    code: &str,
) -> SecondFactorOutcome {
    in_txn!(db, account, |auth| store
        .use_recovery_code_in(&auth, budget, code))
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

/// One racing check in its own transaction on its own connection: the outcome (committed), or
/// the structured error of any step (rolled back).
async fn race(
    db: DatabaseConnection,
    store: MfaStore,
    budget: Arc<SecondFactorBudget>,
    code: String,
    recovery: bool,
) -> Result<SecondFactorOutcome, RaceError> {
    with_auth_transaction(&db, async |auth| {
        let auth = auth.account_locked(ALICE).advance::<Mfa>();
        if recovery {
            store.use_recovery_code_in(&auth, &budget, &code).await
        } else {
            store.verify_totp_in(&auth, &budget, &code).await
        }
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
async fn exactly_one_winner(database: &TestDatabase, store: &MfaStore, code: &str, recovery: bool) {
    let budget = Arc::new(ample().await);
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let connections = database.independent_connections(8).await;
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
                let result = race(db.clone(), store, budget, code, recovery).await;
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
                database.backend() == DatabaseBackend::Sqlite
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
    store: &MfaStore,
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

/// The store over a migrated database, reading `clock` (each call migrates again, which finds
/// nothing to run, so a test can have stores on several clocks).
async fn ready_store(database: &TestDatabase, clock: Arc<dyn Clock>) -> MfaStore {
    let ready = migrate_mfa(&database.db)
        .await
        .expect("migrate")
        .with_clock(clock);
    MfaStore::connect_with(&ready, keys()).expect("store")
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
    db.execute_unprepared(sql).await.expect("statement");
}

fn placeholder(backend: DatabaseBackend, index: usize) -> String {
    match backend {
        DatabaseBackend::Postgres => format!("${index}"),
        _ => "?".to_owned(),
    }
}

// --- Startup contract ------------------------------------------------------------------------------

/// The MFA set creates both tables and the store connects from its `ForgeReady`.
async fn the_mfa_set_makes_the_store_ready(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = migrate_mfa(&database.db).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(TableSpec::table)
            .collect::<Vec<_>>(),
        [TOTP_TABLE, RECOVERY_TABLE]
    );
    let store = MfaStore::connect_with(&ready, keys()).expect("store");
    assert_eq!(
        store.status(ALICE).await.expect("status"),
        MfaStatus {
            totp_enabled_at: None,
            totp_enrollment_staged: false,
            recovery_codes_remaining: 0
        }
    );
    database.cleanup().await;
}

/// Without the MFA domain extended the store refuses to connect, naming exactly both tables and
/// the domain to extend; no MFA table exists.
async fn without_the_mfa_domain_the_store_names_both_tables(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = MfaStore::connect_with(&ready, keys()).expect_err("mfa not extended");
    assert_eq!(error.domain(), &MFA_DOMAIN);
    assert_eq!(
        error.unverified(),
        [
            SchemaGap::Table(TOTP_TABLE),
            SchemaGap::Table(RECOVERY_TABLE)
        ]
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.auth.mfa`'s migrations"),
        "{error}"
    );
    assert!(!has_table(&database.db, TOTP_TABLE).await);
    assert!(!has_table(&database.db, RECOVERY_TABLE).await);
    database.cleanup().await;
}

/// A stand-in for the auth domain (`com.astercosm.forge.auth`, tokens and cooldowns), whose own
/// sets arrive later: one table, to prove the two domains coexist.
mod auth_domain {
    use super::*;

    pub(super) mod probe {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "aster_forge_auth_probe")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    pub(super) const ENTRY: &str = "com.astercosm.forge.auth/m20261203_000001_probe";

    fn create(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new("aster_forge_auth_probe"))
            .if_not_exists()
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .to_owned()
    }

    const PROBE: CreateForgeTable = CreateForgeTable::new(
        "m20261203_000001_probe",
        ForgeTableName::new("aster_forge_auth_probe"),
        create,
        &[],
    );

    pub(super) fn set() -> ForgeMigrationSet {
        ForgeMigrationSet::new(
            ReverseDns::new("com.astercosm.forge.auth"),
            vec![TableSpec::of::<probe::Entity>()],
        )
        .entry(PROBE)
    }
}

/// One product extends the auth domain and the MFA domain: both run, both are recorded under
/// their own prefix, the store connects, and running again changes nothing. Dropping either
/// domain from the build later (the `mfa` feature toggled off, say) is refused as unknown history
/// naming exactly that domain's entries, before any change.
async fn the_auth_and_mfa_domains_extend_together(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let both = || {
        ForgeMigrations::new()
            .extend(auth_domain::set())
            .extend(aster_forge_auth::mfa::migrations())
    };
    let ready = run_product_migrations::<NoProduct>(&database.db, both(), &lock())
        .await
        .expect("both domains");
    MfaStore::connect_with(&ready, keys()).expect("mfa store");
    let rows = database
        .db
        .query_all_raw(Statement::from_string(
            database.backend(),
            "SELECT version FROM aster_forge_migrations ORDER BY version".to_owned(),
        ))
        .await
        .expect("history");
    let mut recorded: Vec<String> = rows
        .iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("version"))
        .collect();
    recorded.sort();
    assert_eq!(
        recorded,
        // Byte order: `.` sorts before `/`, so the MFA domain's entries come first.
        [
            "com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors",
            "com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes",
            auth_domain::ENTRY,
        ]
    );
    run_product_migrations::<NoProduct>(&database.db, both(), &lock())
        .await
        .expect("again: nothing to do");

    let without_mfa = ForgeMigrations::new().extend(auth_domain::set());
    let error = run_product_migrations::<NoProduct>(&database.db, without_mfa, &lock())
        .await
        .expect_err("mfa dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        [
            "com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors",
            "com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes",
        ]
    );

    let without_auth = ForgeMigrations::new().extend(aster_forge_auth::mfa::migrations());
    let error = run_product_migrations::<NoProduct>(&database.db, without_auth, &lock())
        .await
        .expect_err("auth dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(unknown.unknown, [auth_domain::ENTRY]);
    database.cleanup().await;
}

// --- TOTP ------------------------------------------------------------------------------------------

/// At step `S`: `S ± 2` are rejected, `S − 1`, `S` and `S + 1` accepted in increasing order, and
/// every code of the same or an earlier step than the last accepted one is rejected. The
/// confirming code cannot be replayed at login.
async fn totp_window_edges_and_replay(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    // The confirming code (a random secret) is spent: it cannot log in.
    let staged = enrol(db, &store, BOB, &clock).await;
    assert_eq!(
        verify(db, &store, BOB, &budget, &code_at(&staged, T0)).await,
        SecondFactorOutcome::Rejected
    );

    adopt_fixed(db, &store, ALICE).await;
    clock.set(T0 + 10 * STEP + 7);
    let s = clock.now() / STEP;
    let at = |step: i64| raw_code_at(FIXED, step * STEP);
    // With the fixed secret, the codes of S − 3 ..= S + 3 are known to be distinct, so each
    // check below tests exactly the step it names.
    let codes: std::collections::HashSet<String> = (s - 3..=s + 3).map(at).collect();
    assert_eq!(
        codes.len(),
        7,
        "the fixed secret's codes around S are distinct"
    );
    for (step, expected) in [
        (s - 2, SecondFactorOutcome::Rejected),
        (s + 2, SecondFactorOutcome::Rejected),
        (s - 1, SecondFactorOutcome::Accepted),
        (s - 1, SecondFactorOutcome::Rejected), // the same code again
        (s, SecondFactorOutcome::Accepted),
        (s - 1, SecondFactorOutcome::Rejected), // an earlier step
        (s + 1, SecondFactorOutcome::Accepted),
        (s, SecondFactorOutcome::Rejected),
        (s + 1, SecondFactorOutcome::Rejected),
    ] {
        assert_eq!(
            verify(db, &store, ALICE, &budget, &at(step)).await,
            expected,
            "step {} relative to {s}",
            step - s
        );
    }
    // Spaces inside a code are ignored; malformed and wrong codes are rejected.
    clock.set(T0 + 20 * STEP);
    let spaced: String = at(clock.now() / STEP)
        .chars()
        .flat_map(|digit| [digit, ' '])
        .collect();
    assert_eq!(
        verify(db, &store, ALICE, &budget, &spaced).await,
        SecondFactorOutcome::Accepted
    );
    clock.set(T0 + 30 * STEP);
    for rejected in [
        String::new(),
        "12345".to_owned(),
        "1234567".to_owned(),
        "12345a".to_owned(),
        wrong_code(FIXED, clock.now()),
    ] {
        assert_eq!(
            verify(db, &store, ALICE, &budget, &rejected).await,
            SecondFactorOutcome::Rejected,
            "{rejected:?}"
        );
    }
    database.cleanup().await;
}

/// The fixed secret's steps 62 075 368 and 62 075 369 both produce `235522`. Accepted while both
/// are in the window, the code spends the later step, so when the window moves on to
/// 62 075 369 ..= 62 075 371 the same digits are rejected (spending the earlier step would let
/// them in again for 62 075 369).
async fn shared_digits_are_not_accepted_again_when_the_window_moves(backend: Backend) {
    const FIRST: i64 = 62_075_368;
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    adopt_fixed(db, &store, ALICE).await;
    assert_eq!(raw_code_at(FIXED, FIRST * STEP), "235522");
    assert_eq!(raw_code_at(FIXED, (FIRST + 1) * STEP), "235522");
    clock.set(FIRST * STEP + 29);
    assert_eq!(
        verify(db, &store, ALICE, &budget, "235522").await,
        SecondFactorOutcome::Accepted
    );
    clock.set((FIRST + 2) * STEP);
    assert_eq!(
        verify(db, &store, ALICE, &budget, "235522").await,
        SecondFactorOutcome::Rejected,
        "replayed for the later step after the window moved"
    );
    database.cleanup().await;
}

/// A staged secret confirms up to 299 s after staging; at exactly 300 s and at 301 s it has
/// expired. No row, no staged secret and a wrong code are all `Rejected`.
async fn enrolment_expires_exactly_at_300_seconds(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    assert_eq!(TOTP_ENROLLMENT_TTL, Duration::from_mins(5));
    for (after, expected) in [
        (299, SecondFactorOutcome::Accepted),
        (300, SecondFactorOutcome::Rejected),
        (301, SecondFactorOutcome::Rejected),
    ] {
        let account = AccountId::new(100 + after);
        clock.set(T0);
        let enrollment = stage(db, &store, account).await;
        assert_eq!(
            enrollment.expires_at().timestamp(),
            T0 + 300,
            "expires 300 s after staging"
        );
        clock.set(T0 + after);
        let code = code_at(enrollment.secret_base32(), clock.now());
        assert_eq!(
            confirm(db, &store, account, &budget, &code).await,
            expected,
            "{after} s after staging"
        );
    }
    // Nothing staged, nothing enrolled.
    assert_eq!(
        confirm(db, &store, BOB, &budget, &wrong_code(FIXED, T0)).await,
        SecondFactorOutcome::Rejected
    );
    assert_eq!(
        verify(db, &store, BOB, &budget, &raw_code_at(FIXED, T0)).await,
        SecondFactorOutcome::Rejected
    );
    // Staged but not confirmed: login has no active secret.
    let enrollment = stage(db, &store, BOB).await;
    let code = code_at(enrollment.secret_base32(), T0);
    assert_eq!(
        verify(db, &store, BOB, &budget, &code).await,
        SecondFactorOutcome::Rejected
    );
    let wrong = wrong_code(&secret_bytes(enrollment.secret_base32()), T0);
    assert_eq!(
        confirm(db, &store, BOB, &budget, &wrong).await,
        SecondFactorOutcome::Rejected
    );
    let status = store.status(BOB).await.expect("status");
    assert_eq!(status.totp_enabled_at, None);
    assert!(status.totp_enrollment_staged);
    database.cleanup().await;
}

/// Re-enrolling keeps the active secret until the new one is confirmed, then replaces it.
async fn re_enrolment_replaces_the_secret_only_when_confirmed(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    // The old secret is the fixed one, so its codes are known.
    adopt_fixed(db, &store, ALICE).await;
    clock.set(T0 + 2 * STEP);
    let new = stage(db, &store, ALICE).await;
    let new_key = secret_bytes(new.secret_base32());
    assert_eq!(
        verify(db, &store, ALICE, &budget, &raw_code_at(FIXED, clock.now())).await,
        SecondFactorOutcome::Accepted,
        "the old secret works while the new one is staged"
    );
    clock.set(T0 + 4 * STEP);
    assert_eq!(
        confirm(
            db,
            &store,
            ALICE,
            &budget,
            &raw_code_at(&new_key, clock.now())
        )
        .await,
        SecondFactorOutcome::Accepted
    );
    // The first later step where the old code is none of the new secret's window codes, so the
    // rejection below is the old secret being gone, never a coincidence.
    // Each step collides with probability about 3/10^6, so a handful of steps is plenty.
    let later = (6..16)
        .map(|steps| T0 + steps * STEP)
        .find(|unix| {
            !(-1..=1).any(|offset| {
                raw_code_at(&new_key, unix + offset * STEP) == raw_code_at(FIXED, *unix)
            })
        })
        .expect("a step without a collision");
    clock.set(later);
    assert_eq!(
        verify(db, &store, ALICE, &budget, &raw_code_at(FIXED, later)).await,
        SecondFactorOutcome::Rejected,
        "the old secret is gone"
    );
    assert_eq!(
        verify(db, &store, ALICE, &budget, &raw_code_at(&new_key, later)).await,
        SecondFactorOutcome::Accepted
    );
    let status = store.status(ALICE).await.expect("status");
    assert_eq!(
        status.totp_enabled_at.map(|at| at.timestamp()),
        Some(T0 + 4 * STEP)
    );
    assert!(!status.totp_enrollment_staged);
    database.cleanup().await;
}

/// An envelope copied to another account, or from the pending slot to the active one, does not
/// open: `SecretUnreadable`, never `Accepted`.
async fn secrets_are_bound_to_their_account_and_slot(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    let secret = enrol(db, &store, ALICE, &clock).await;
    enrol(db, &store, BOB, &clock).await;
    let alice = envelope_of(db, ALICE).await;
    let backend = database.backend();
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "UPDATE {TOTP_TABLE} SET secret_envelope = {} WHERE account_id = {BOB}",
            placeholder(backend, 1)
        ),
        [alice.clone().into()],
    ))
    .await
    .expect("copy alice's envelope to bob");
    clock.set(T0 + 2 * STEP);
    let error = in_txn!(db, BOB, |auth| store.verify_totp_in(
        &auth,
        &budget,
        &code_at(&secret, clock.now())
    ))
    .expect_err("another account's envelope");
    assert!(
        matches!(error, MfaStoreError::SecretUnreadable(Some(_))),
        "{error:?}"
    );

    // A staged (pending) envelope moved into the active slot.
    let pending = stage(db, &store, ALICE).await;
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "UPDATE {TOTP_TABLE} SET secret_envelope = pending_envelope WHERE account_id = {ALICE}"
        ),
        [],
    ))
    .await
    .expect("move the pending envelope");
    let error = in_txn!(db, ALICE, |auth| store.verify_totp_in(
        &auth,
        &budget,
        &code_at(pending.secret_base32(), clock.now())
    ))
    .expect_err("pending envelope in the active slot");
    assert!(
        matches!(error, MfaStoreError::SecretUnreadable(Some(_))),
        "{error:?}"
    );
    database.cleanup().await;
}

/// A store with a new key and the previous one opens old secrets and seals them again with the
/// new key when it accepts a code; afterwards the new key alone opens them.
async fn key_rotation_reseals_on_acceptance(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let ready = migrate_mfa(&database.db)
        .await
        .expect("migrate")
        .with_clock(clock.clone());
    let db = &database.db;
    let (old_key, new_key) = (MasterKey::generate(), MasterKey::generate());
    let old = MfaStore::connect_with(&ready, MfaSecretKeys::new(old_key.clone())).expect("store");
    let budget = ample().await;
    let secret = enrol(db, &old, ALICE, &clock).await;
    let sealed_with_old = envelope_of(db, ALICE).await;

    let new_only =
        MfaStore::connect_with(&ready, MfaSecretKeys::new(new_key.clone())).expect("store");
    clock.set(T0 + 2 * STEP);
    let error = in_txn!(db, ALICE, |auth| new_only.verify_totp_in(
        &auth,
        &budget,
        &code_at(&secret, clock.now())
    ))
    .expect_err("the new key alone cannot open it yet");
    assert!(
        matches!(error, MfaStoreError::SecretUnreadable(Some(_))),
        "{error:?}"
    );

    let rotating =
        MfaStore::connect_with(&ready, MfaSecretKeys::new(new_key).with_previous(old_key))
            .expect("store");
    assert_eq!(
        verify(
            db,
            &rotating,
            ALICE,
            &budget,
            &code_at(&secret, clock.now())
        )
        .await,
        SecondFactorOutcome::Accepted
    );
    assert_ne!(
        envelope_of(db, ALICE).await,
        sealed_with_old,
        "sealed again"
    );
    clock.set(T0 + 4 * STEP);
    assert_eq!(
        verify(
            db,
            &new_only,
            ALICE,
            &budget,
            &code_at(&secret, clock.now())
        )
        .await,
        SecondFactorOutcome::Accepted
    );
    database.cleanup().await;
}

/// Concurrent verifications of one code, each in its own transaction on its own connection:
/// exactly one is accepted.
async fn concurrent_verifications_of_one_code_have_one_winner(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    adopt_fixed(&database.db, &store, ALICE).await;
    clock.set(T0 + 2 * STEP);
    exactly_one_winner(&database, &store, &raw_code_at(FIXED, T0 + 2 * STEP), false).await;
    database.cleanup().await;
}

/// A product's own secret, decrypted with its key and context (here `AsterDrive`'s v1 fixture),
/// is adopted as the active secret and verifies; a secret of the wrong size is refused.
async fn a_product_secret_is_adopted(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let drive_secret = aster_forge_crypto::decrypt_secret(
        b"forge-secret-envelope-test-master-key",
        b"asterdrive:mfa-secret:v1",
        b"mfa_factor:7:totp",
        "v1:AAECAwQFBgcICQoL:pt1VIrNAcBeWaV0OT5oopWy1VJSEeAF3WeFu3yRJ_EE",
    )
    .expect("AsterDrive's fixture");
    let enabled = chrono::DateTime::from_timestamp(T0 - 86_400, 0).expect("time");
    in_txn!(db, ALICE, |auth| store.adopt_totp_secret_in(
        &auth,
        &drive_secret,
        enabled,
        None
    ))
    .expect("adopt");
    assert_eq!(
        verify(
            db,
            &store,
            ALICE,
            &ample().await,
            &raw_code_at(&drive_secret, T0)
        )
        .await,
        SecondFactorOutcome::Accepted
    );
    assert_eq!(
        store.status(ALICE).await.expect("status").totp_enabled_at,
        Some(enabled)
    );
    for length in [15, 65] {
        let error = committed!(db, BOB, |auth| store.adopt_totp_secret_in(
            &auth,
            &vec![1_u8; length],
            enabled,
            None
        ))
        .expect_err("wrong size");
        assert!(
            matches!(
                error,
                MfaStoreError::InvalidEntry {
                    field: MfaField::AdoptedSecret,
                    problem: MfaFieldProblem::OutOfRange { min: 16, max: 64 }
                }
            ),
            "{error:?}"
        );
    }
    assert_eq!(
        store.status(BOB).await.expect("status").totp_enabled_at,
        None
    );
    assert_eq!(
        count_rows(db, TOTP_TABLE, BOB).await,
        0,
        "an InvalidEntry is refused before the factor row's lock, so not even an empty row stays"
    );
    database.cleanup().await;
}

/// The product's replay state is carried over: a code the product accepted just before the
/// import (the latest step in its used-step records is the high-water mark) is rejected after
/// it, and the next step's code is accepted. Without a mark the same code is accepted, which is
/// why `None` needs the product's TOTP verification stopped for 90 s first. A mark after the
/// current window is refused after the factor row's lock: rolled back, nothing stays; committed
/// anyway, only the empty factor row the lock inserted stays, and no factor.
async fn an_adopted_secret_keeps_the_product_replay_state(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0 + 7);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    let enabled = chrono::DateTime::from_timestamp(T0 - 86_400, 0).expect("time");
    let current = TotpStep::containing(clock.now()).expect("after 1970");
    // The product accepted the code of the current step, then the import runs.
    let accepted = raw_code_at(FIXED, clock.now());
    let next = raw_code_at(FIXED, clock.now() + STEP);
    in_txn!(db, ALICE, |auth| store.adopt_totp_secret_in(
        &auth,
        FIXED,
        enabled,
        Some(current)
    ))
    .expect("adopt with the product's mark");
    assert_eq!(
        verify(db, &store, ALICE, &budget, &accepted).await,
        SecondFactorOutcome::Rejected,
        "the code the product accepted is spent"
    );
    assert_eq!(
        verify(db, &store, ALICE, &budget, &next).await,
        SecondFactorOutcome::Accepted
    );
    // Without a mark the replay marker starts empty.
    in_txn!(db, BOB, |auth| store
        .adopt_totp_secret_in(&auth, FIXED, enabled, None))
    .expect("adopt without a mark");
    assert_eq!(
        verify(db, &store, BOB, &budget, &accepted).await,
        SecondFactorOutcome::Accepted
    );
    // The last step of the window is a valid mark; one after it is not.
    let carol = AccountId::new(9);
    let last = TotpStep::new(current.get() + 1).expect("step");
    in_txn!(db, carol, |auth| store.adopt_totp_secret_in(
        &auth,
        FIXED,
        enabled,
        Some(last)
    ))
    .expect("the window's last step");
    assert_eq!(
        verify(db, &store, carol, &budget, &next).await,
        SecondFactorOutcome::Rejected
    );
    let dave = AccountId::new(10);
    let after = TotpStep::new(current.get() + 2).expect("step");
    let error = in_txn!(db, dave, |auth| store.adopt_totp_secret_in(
        &auth,
        FIXED,
        enabled,
        Some(after)
    ))
    .expect_err("after the window");
    assert!(
        matches!(error, MfaStoreError::AdoptedStepAfterTheWindow),
        "{error:?}"
    );
    assert_eq!(count_rows(db, TOTP_TABLE, dave).await, 0, "rolled back");
    let error = committed!(db, dave, |auth| store.adopt_totp_secret_in(
        &auth,
        FIXED,
        enabled,
        Some(after)
    ))
    .expect_err("after the window");
    assert!(
        matches!(error, MfaStoreError::AdoptedStepAfterTheWindow),
        "{error:?}"
    );
    assert_eq!(
        count_rows(db, TOTP_TABLE, dave).await,
        1,
        "committed anyway: the empty factor row the lock inserted"
    );
    assert_eq!(
        store.status(dave).await.expect("status"),
        MfaStatus {
            totp_enabled_at: None,
            totp_enrollment_staged: false,
            recovery_codes_remaining: 0
        },
        "and no factor"
    );
    database.cleanup().await;
}

/// Timestamps stay in the one range every backend stores, the shared check's 1000-01-01T00:00:00
/// to `LATEST_STORABLE` (9999-12-31T23:59:59.499999, `MySQL`'s documented `DATETIME` range, the
/// strictest): an adopted `enabled_at` at both bounds is stored and read back exactly, one
/// microsecond outside is refused, and so is one inside a leap second; a clock before the epoch,
/// or so late that an enrolment's expiry would pass `LATEST_STORABLE` (by one microsecond), is
/// `Clock`, with nothing written.
async fn timestamps_stay_in_the_stored_range(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let secret = [3_u8; 20];
    let first = chrono::DateTime::from_timestamp_micros(-30_610_224_000_000_000).expect("time");
    let last = chrono::DateTime::from_timestamp_micros(253_402_300_799_499_999).expect("time");
    for (account, at) in [(ALICE, first), (BOB, last)] {
        in_txn!(db, account, |auth| store
            .adopt_totp_secret_in(&auth, &secret, at, None))
        .expect("a bound is stored");
        assert_eq!(
            store.status(account).await.expect("status").totp_enabled_at,
            Some(at)
        );
    }
    for at in [
        first - chrono::Duration::microseconds(1),
        last + chrono::Duration::microseconds(1),
    ] {
        let error = committed!(db, AccountId::new(9), |auth| store
            .adopt_totp_secret_in(&auth, &secret, at, None))
        .expect_err("outside the stored range");
        assert!(
            matches!(
                error,
                MfaStoreError::InvalidEntry {
                    field: MfaField::AdoptedEnabledAt,
                    problem: MfaFieldProblem::Timestamp(
                        TimestampProblem::BeforeYear1000 | TimestampProblem::AfterYear9999
                    )
                }
            ),
            "{error:?}"
        );
    }
    let leap = chrono::NaiveDate::from_ymd_opt(2016, 12, 31)
        .and_then(|date| date.and_hms_nano_opt(23, 59, 59, 1_000_000_000))
        .expect("leap second")
        .and_utc();
    let error = committed!(db, AccountId::new(9), |auth| store
        .adopt_totp_secret_in(&auth, &secret, leap, None))
    .expect_err("inside a leap second");
    assert!(
        matches!(
            error,
            MfaStoreError::InvalidEntry {
                field: MfaField::AdoptedEnabledAt,
                problem: MfaFieldProblem::Timestamp(TimestampProblem::LeapSecond)
            }
        ),
        "{error:?}"
    );
    // The latest microsecond to stage: its enrolment expiry is exactly `LATEST_STORABLE`; one
    // microsecond later is `Clock`.
    let ttl = chrono::TimeDelta::from_std(TOTP_ENROLLMENT_TTL).expect("ttl");
    clock.0.set(LATEST_STORABLE - ttl);
    let enrollment = stage(db, &store, AccountId::new(12)).await;
    assert_eq!(enrollment.expires_at(), LATEST_STORABLE);
    clock.0.advance(chrono::TimeDelta::microseconds(1));
    let error = committed!(db, AccountId::new(13), |auth| store
        .stage_totp_in(&auth, "Aster", "alice"))
    .expect_err("one microsecond too late");
    assert!(matches!(error, MfaStoreError::Clock), "{error:?}");
    // A whole-second clock: the latest second to stage expires at 9999-12-31T23:59:59Z.
    let last_second = 253_402_300_799;
    let latest = last_second - 300;
    clock.set(latest);
    let enrollment = stage(db, &store, AccountId::new(10)).await;
    assert_eq!(enrollment.expires_at().timestamp(), last_second);
    // Review regression (local round 2): confirming later is not a clock error, up to the last
    // second every backend stores; the staged secret is simply confirmable until it expires.
    clock.set(latest + 299);
    let code = code_at(enrollment.secret_base32(), clock.now());
    assert_eq!(
        confirm(db, &store, AccountId::new(10), &ample().await, &code).await,
        SecondFactorOutcome::Accepted
    );
    for too_late_or_early in [latest + 1, last_second + 1, -1] {
        clock.set(too_late_or_early);
        let error = committed!(db, AccountId::new(11), |auth| store
            .stage_totp_in(&auth, "Aster", "alice"))
        .expect_err("clock out of range");
        assert!(matches!(error, MfaStoreError::Clock), "{error:?}");
    }
    assert!(
        !store
            .status(AccountId::new(11))
            .await
            .expect("status")
            .totp_enrollment_staged
    );
    database.cleanup().await;
}

/// Labels are checked before anything is read or written.
async fn invalid_labels_write_nothing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let long = "x".repeat(256);
    for (issuer, label, field, problem) in [
        ("", "alice", MfaField::Issuer, MfaFieldProblem::Empty),
        ("Aster", "", MfaField::AccountLabel, MfaFieldProblem::Empty),
        (
            "Ast:er",
            "alice",
            MfaField::Issuer,
            MfaFieldProblem::ContainsColon,
        ),
        (
            "Aster",
            "al:ice",
            MfaField::AccountLabel,
            MfaFieldProblem::ContainsColon,
        ),
        (
            long.as_str(),
            "alice",
            MfaField::Issuer,
            MfaFieldProblem::TooLong { max_bytes: 255 },
        ),
    ] {
        let error = committed!(db, ALICE, |auth| store.stage_totp_in(&auth, issuer, label))
            .expect_err("invalid label");
        assert!(
            matches!(&error, MfaStoreError::InvalidEntry { field: f, problem: p } if *f == field && *p == problem),
            "{error:?}"
        );
    }
    assert!(
        !store
            .status(ALICE)
            .await
            .expect("status")
            .totp_enrollment_staged
    );
    assert_eq!(
        count_rows(db, TOTP_TABLE, ALICE).await,
        0,
        "no factor row a later enrolment could reuse"
    );
    in_txn!(db, ALICE, |auth| store.stage_totp_in(
        &auth,
        &"x".repeat(255),
        "alice"
    ))
    .expect("255 bytes is allowed");
    database.cleanup().await;
}

// --- Recovery codes ----------------------------------------------------------------------------------

/// Codes are used at most once, only for their account, in any input form; replacing them
/// invalidates the old set.
async fn recovery_codes_are_single_use_and_per_account(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    let codes =
        in_txn!(db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 10)).expect("codes");
    let codes: Vec<String> = codes.codes().into_iter().map(str::to_owned).collect();
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        10
    );

    assert_eq!(
        use_code(db, &store, BOB, &budget, &codes[0]).await,
        SecondFactorOutcome::Rejected,
        "never for another account"
    );
    assert_eq!(
        use_code(db, &store, ALICE, &budget, &codes[0]).await,
        SecondFactorOutcome::Accepted
    );
    assert_eq!(
        use_code(db, &store, ALICE, &budget, &codes[0]).await,
        SecondFactorOutcome::Rejected,
        "at most once"
    );
    let typed = codes[1].to_lowercase().replace('-', " ");
    assert_eq!(
        use_code(db, &store, ALICE, &budget, &typed).await,
        SecondFactorOutcome::Accepted
    );
    for malformed in ["", "not-a-code", "ABCD-EFGH-2345-678"] {
        assert_eq!(
            use_code(db, &store, ALICE, &budget, malformed).await,
            SecondFactorOutcome::Rejected
        );
    }
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        8
    );

    let fresh = in_txn!(db, ALICE, |auth| store
        .replace_recovery_codes_in(&auth, MAX_RECOVERY_CODES))
    .expect("codes");
    assert_eq!(fresh.codes().len(), 32);
    assert_eq!(
        use_code(db, &store, ALICE, &budget, &codes[2]).await,
        SecondFactorOutcome::Rejected,
        "replaced"
    );
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        32
    );
    database.cleanup().await;
}

/// Counts are 1 to 32; a refused count changes nothing: after each refused request the
/// account's code rows (hash and whether used) are exactly the ones before it.
async fn recovery_code_counts_are_1_to_32(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let all = in_txn!(db, ALICE, |auth| store
        .replace_recovery_codes_in(&auth, MAX_RECOVERY_CODES))
    .expect("codes");
    assert_eq!(all.codes().len(), 32);
    let before = recovery_rows(db, ALICE).await;
    assert_eq!(before.len(), 32);
    for count in [0, MAX_RECOVERY_CODES + 1] {
        let error = committed!(db, ALICE, |auth| store
            .replace_recovery_codes_in(&auth, count))
        .expect_err("count out of range");
        assert!(
            matches!(
                error,
                MfaStoreError::InvalidEntry {
                    field: MfaField::RecoveryCodeCount,
                    problem: MfaFieldProblem::OutOfRange { min: 1, max: 32 }
                }
            ),
            "{error:?}"
        );
        assert_eq!(
            recovery_rows(db, ALICE).await,
            before,
            "count {count}: the codes are unchanged"
        );
    }
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        32,
        "a refused count changes nothing"
    );
    let one = in_txn!(db, BOB, |auth| store.replace_recovery_codes_in(&auth, 1)).expect("one");
    assert_eq!(one.codes().len(), 1);
    database.cleanup().await;
}

/// Concurrent uses of one recovery code, each in its own transaction on its own connection:
/// exactly one succeeds.
async fn concurrent_recovery_code_use_has_one_winner(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let codes = in_txn!(&database.db, ALICE, |auth| store
        .replace_recovery_codes_in(&auth, 3))
    .expect("codes");
    exactly_one_winner(&database, &store, codes.codes()[0], true).await;
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        2
    );
    database.cleanup().await;
}

/// Deleting an account's factors removes its rows only.
async fn deleting_an_account_removes_its_factors_only(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    for account in [ALICE, BOB] {
        enrol(db, &store, account, &clock).await;
        let codes = in_txn!(db, account, |auth| store
            .replace_recovery_codes_in(&auth, 4))
        .expect("codes");
        assert_eq!(codes.codes().len(), 4);
    }
    assert_eq!(
        in_txn!(db, ALICE, |auth| store.delete_account_in(&auth)).expect("delete"),
        MfaRemoval {
            totp_factor: true,
            recovery_codes: 4
        }
    );
    assert_eq!(
        store.status(ALICE).await.expect("status"),
        MfaStatus {
            totp_enabled_at: None,
            totp_enrollment_staged: false,
            recovery_codes_remaining: 0
        }
    );
    let bob = store.status(BOB).await.expect("status");
    assert!(bob.totp_enabled_at.is_some());
    assert_eq!(bob.recovery_codes_remaining, 4);
    assert_eq!(
        in_txn!(db, ALICE, |auth| store.delete_account_in(&auth)).expect("delete again"),
        MfaRemoval {
            totp_factor: false,
            recovery_codes: 0
        }
    );
    database.cleanup().await;
}

/// A rolled-back transaction spends nothing: the product's flow and the spent code commit
/// together or not at all.
async fn a_rolled_back_check_spends_nothing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    let secret = enrol(db, &store, ALICE, &clock).await;
    let codes =
        in_txn!(db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 2)).expect("codes");
    clock.set(T0 + 2 * STEP);
    let code = code_at(&secret, clock.now());
    // Both checks succeed, then the product's own step fails: the callback's error rolls back.
    let error = with_auth_transaction(db, async |auth| {
        let auth = auth.account_locked(ALICE).advance::<Mfa>();
        assert_eq!(
            store.verify_totp_in(&auth, &budget, &code).await?,
            SecondFactorOutcome::Accepted
        );
        assert_eq!(
            store
                .use_recovery_code_in(&auth, &budget, codes.codes()[0])
                .await?,
            SecondFactorOutcome::Accepted
        );
        Err::<(), _>(MfaStoreError::Clock)
    })
    .await
    .expect_err("rolled back");
    assert!(matches!(error, MfaStoreError::Clock), "{error:?}");
    assert_eq!(
        verify(db, &store, ALICE, &budget, &code).await,
        SecondFactorOutcome::Accepted
    );
    assert_eq!(
        use_code(db, &store, ALICE, &budget, codes.codes()[0]).await,
        SecondFactorOutcome::Accepted
    );
    database.cleanup().await;
}

/// `with_auth_transaction`: the callback gets the witness, never the raw transaction; its `Ok`
/// commits what it spent, and an error rolls it back.
async fn with_auth_transaction_commits_or_rolls_back(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    adopt_fixed(db, &store, ALICE).await;
    let codes =
        in_txn!(db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 2)).expect("codes");
    let recovery = codes.codes()[0].to_owned();
    clock.set(T0 + 2 * STEP);
    let code = raw_code_at(FIXED, clock.now());

    let outcome = with_auth_transaction(db, async |auth| {
        let mfa = auth.account_locked(ALICE).advance::<Mfa>();
        let outcome = store.verify_totp_in(&mfa, &budget, &code).await?;
        Ok::<_, MfaStoreError>(outcome)
    })
    .await
    .expect("committed");
    assert_eq!(outcome, SecondFactorOutcome::Accepted);
    assert_eq!(
        verify(db, &store, ALICE, &budget, &code).await,
        SecondFactorOutcome::Rejected,
        "the committed step is spent"
    );

    let error = with_auth_transaction(db, async |auth| {
        let mfa = auth.account_locked(ALICE).advance::<Mfa>();
        let used = store.use_recovery_code_in(&mfa, &budget, &recovery).await?;
        assert_eq!(used, SecondFactorOutcome::Accepted);
        // A later failure: the transaction rolls back.
        Err::<(), _>(MfaStoreError::Clock)
    })
    .await
    .expect_err("the callback failed");
    assert!(matches!(error, MfaStoreError::Clock), "{error:?}");
    assert_eq!(
        use_code(db, &store, ALICE, &budget, &recovery).await,
        SecondFactorOutcome::Accepted,
        "the rolled-back use spent nothing"
    );
    database.cleanup().await;
}

// --- Budget ----------------------------------------------------------------------------------------------

/// With the budget spent, a valid code is `Limited` and the store is not touched: the same code
/// (TOTP step and recovery code) is still accepted once the budget refills. Scopes keep budgets
/// apart. And with both tables dropped, a limited attempt still answers: it never queries.
async fn an_exhausted_budget_never_touches_the_store(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let secret = enrol(db, &store, ALICE, &clock).await;
    let codes =
        in_txn!(db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 2)).expect("codes");
    let recovery = codes.codes()[0].to_owned();

    // The budget's own clock, so refilling it does not move the TOTP window.
    let budget_clock = TestClock::at(T0);
    let cache = memory();
    let login = budget_on(
        cache.clone(),
        &budget_clock,
        2,
        60,
        "com.example.test.mfa-login",
    )
    .await;
    let sensitive = budget_on(
        cache,
        &budget_clock,
        2,
        60,
        "com.example.test.mfa-sensitive",
    )
    .await;
    clock.set(T0 + 2 * STEP);
    let code = code_at(&secret, clock.now());
    let wrong = wrong_code(&secret_bytes(&secret), clock.now());
    for _ in 0..2 {
        assert_eq!(
            verify(db, &store, ALICE, &login, &wrong).await,
            SecondFactorOutcome::Rejected
        );
    }
    assert_eq!(
        verify(db, &store, ALICE, &login, &code).await,
        SecondFactorOutcome::Limited {
            retry_after: Duration::from_mins(1)
        }
    );
    assert_eq!(
        use_code(db, &store, ALICE, &login, &recovery).await,
        SecondFactorOutcome::Limited {
            retry_after: Duration::from_mins(1)
        }
    );
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        2,
        "the limited attempt spent nothing"
    );
    // Another account and another scope have their own budgets.
    assert_eq!(
        verify(db, &store, BOB, &login, &wrong).await,
        SecondFactorOutcome::Rejected
    );
    assert_eq!(
        use_code(db, &store, ALICE, &sensitive, "AAAA-AAAA-AAAA-AAAA").await,
        SecondFactorOutcome::Rejected
    );
    // Refilled: the code the limited attempt carried is still unspent.
    budget_clock.advance(60);
    assert_eq!(
        verify(db, &store, ALICE, &login, &code).await,
        SecondFactorOutcome::Accepted
    );
    budget_clock.advance(60);
    assert_eq!(
        use_code(db, &store, ALICE, &login, &recovery).await,
        SecondFactorOutcome::Accepted
    );

    // The two refills are spent again. Take the tables away: a limited attempt does not query.
    execute(db, &format!("DROP TABLE {RECOVERY_TABLE}")).await;
    execute(db, &format!("DROP TABLE {TOTP_TABLE}")).await;
    assert_eq!(
        verify(db, &store, ALICE, &login, &code).await,
        SecondFactorOutcome::Limited {
            retry_after: Duration::from_mins(1)
        }
    );
    assert_eq!(
        use_code(db, &store, ALICE, &login, &recovery).await,
        SecondFactorOutcome::Limited {
            retry_after: Duration::from_mins(1)
        }
    );
    database.cleanup().await;
}

/// A full bucket map refuses a new account's budget: not admitted, as an error, and the store is
/// not touched (the tables are gone). Neither account has a factor, so any code is `Rejected`.
async fn a_full_budget_map_is_not_admitted(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let cache: Arc<dyn CacheBackend> = Arc::new(
        MemoryCache::new(60, CacheMetrics::disabled()).with_gcra_capacity(NonZeroUsize::MIN),
    );
    let budget = budget_on(cache, &clock, 5, 60, "com.example.test.mfa-login").await;
    assert_eq!(
        verify(db, &store, ALICE, &budget, "000000").await,
        SecondFactorOutcome::Rejected
    );
    execute(db, &format!("DROP TABLE {TOTP_TABLE}")).await;
    let error = in_txn!(db, BOB, |auth| store
        .verify_totp_in(&auth, &budget, "000000"))
    .expect_err("the map is full");
    assert!(
        matches!(
            error,
            MfaStoreError::Budget(SecondFactorBudgetError::CapacityExhausted)
        ),
        "{error:?}"
    );
    database.cleanup().await;
}

/// A fault injected with a trigger that fires only once the operation's earlier write has
/// happened, so a test that sees the fault knows that write came first; if the earlier write had
/// not happened, nothing fails and the test's `expect_err` reports it.
#[derive(Clone, Copy)]
enum Fault {
    /// Inserting a recovery code fails once none of the account's old codes is left (the
    /// replacement's delete ran).
    CodeInsertAfterOldCodesDeleted,
    /// Deleting a recovery code fails once the account's TOTP factor row is gone (the account
    /// delete's first statement ran).
    CodeDeleteAfterFactorDeleted,
}

/// Installs `fault` the way each backend raises from a trigger.
async fn inject_fault(database: &TestDatabase, fault: Fault) {
    let (name, event, row, precondition) = match fault {
        Fault::CodeInsertAfterOldCodesDeleted => (
            "forge_fault_code_insert",
            "INSERT",
            "NEW",
            format!(
                "(SELECT COUNT(*) FROM {RECOVERY_TABLE} WHERE account_id = NEW.account_id) = 0"
            ),
        ),
        Fault::CodeDeleteAfterFactorDeleted => (
            "forge_fault_code_delete",
            "DELETE",
            "OLD",
            format!("(SELECT COUNT(*) FROM {TOTP_TABLE} WHERE account_id = OLD.account_id) = 0"),
        ),
    };
    let db = &database.db;
    match database.backend() {
        DatabaseBackend::Sqlite => {
            execute(
                db,
                &format!(
                    "CREATE TRIGGER {name} BEFORE {event} ON {RECOVERY_TABLE} \
                     WHEN {precondition} BEGIN SELECT RAISE(ABORT, 'injected fault'); END"
                ),
            )
            .await;
        }
        DatabaseBackend::Postgres => {
            execute(
                db,
                &format!(
                    "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                     IF {precondition} THEN RAISE EXCEPTION 'injected fault'; END IF; \
                     RETURN {row}; END $$"
                ),
            )
            .await;
            execute(
                db,
                &format!(
                    "CREATE TRIGGER {name} BEFORE {event} ON {RECOVERY_TABLE} \
                     FOR EACH ROW EXECUTE FUNCTION {name}()"
                ),
            )
            .await;
        }
        DatabaseBackend::MySql => {
            execute(
                db,
                &format!(
                    "CREATE TRIGGER {name} BEFORE {event} ON {RECOVERY_TABLE} FOR EACH ROW \
                     BEGIN IF {precondition} THEN \
                     SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected fault'; END IF; END"
                ),
            )
            .await;
        }
        other => panic!("no fault injection for {other:?}"),
    }
}

/// A store error part-way through a write is rolled back with everything before it, when the
/// caller's transaction returns the error as products do (`in_txn!`): replacing recovery codes
/// deletes the old ones before its insert fails, and deleting an account removes the TOTP factor
/// before the recovery-code delete fails. Each fault fires only after that first write (`Fault`),
/// so the first write did happen. Afterwards the old codes and the factor still work. A helper
/// that committed on a store error would keep the first write and fail here.
async fn a_failed_write_rolls_back_its_earlier_writes(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    let secret = enrol(db, &store, ALICE, &clock).await;
    let codes =
        in_txn!(db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 3)).expect("codes");

    inject_fault(&database, Fault::CodeInsertAfterOldCodesDeleted).await;
    let error = in_txn!(db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 3))
        .expect_err("the insert fails after the delete");
    assert!(matches!(error, MfaStoreError::Database(_)), "{error:?}");
    assert_eq!(
        use_code(db, &store, ALICE, &budget, codes.codes()[0]).await,
        SecondFactorOutcome::Accepted,
        "the old codes survived the failed replacement"
    );

    inject_fault(&database, Fault::CodeDeleteAfterFactorDeleted).await;
    let error = in_txn!(db, ALICE, |auth| store.delete_account_in(&auth))
        .expect_err("the recovery-code delete fails after the factor delete");
    assert!(matches!(error, MfaStoreError::Database(_)), "{error:?}");
    clock.set(T0 + 2 * STEP);
    assert_eq!(
        verify(db, &store, ALICE, &budget, &code_at(&secret, clock.now())).await,
        SecondFactorOutcome::Accepted,
        "the factor survived the failed delete"
    );
    database.cleanup().await;
}

/// A cache whose shared store (Redis) is down, deciding as `RedisCache` does during an outage:
/// `Local` decides with this instance's bucket (here a memory cache), `Refuse` is `Unavailable`.
struct RedisDown {
    local: MemoryCache,
}

#[async_trait::async_trait]
impl CacheBackend for RedisDown {
    fn backend_name(&self) -> &'static str {
        "redis-down"
    }

    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        Ok(())
    }

    async fn get_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }

    async fn take_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }

    async fn set_bytes(&self, _key: &str, _value: Vec<u8>, _ttl_secs: Option<u64>) {}

    async fn set_bytes_if_absent(
        &self,
        _key: &str,
        _value: Vec<u8>,
        _ttl_secs: Option<u64>,
    ) -> bool {
        false
    }

    async fn increment(&self, _key: &str, _delta: u64, _ttl_secs: Option<u64>) -> Option<u64> {
        None
    }

    async fn check_gcra_support(
        &self,
        _eviction: RedisEvictionPolicy,
    ) -> Result<(), aster_forge_cache::GcraStartupError> {
        Ok(())
    }

    async fn gcra_acquire(
        &self,
        ready: &aster_forge_cache::GcraReady,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn Clock,
        fallback: GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        match fallback {
            GcraFallback::Local => {
                let local = self
                    .local
                    .gcra_acquire(ready, key, limit, clock, fallback)
                    .await?;
                Ok(aster_forge_cache::GcraOutcome::new(
                    local.decision(),
                    aster_forge_cache::GcraSource::LocalFallback,
                ))
            }
            GcraFallback::Refuse => Err(aster_forge_cache::GcraError::Unavailable),
        }
    }

    async fn delete(&self, _key: &str) {}

    async fn invalidate_prefix(&self, _prefix: &str) {}
}

/// While Redis is down, the budget applies the fallback the product chose: `Local` keeps checking
/// against this instance's bucket (codes verify, and the local budget limits), `Refuse` admits
/// nothing (`Budget(NoDecision(Unavailable))`, the store untouched, so the code still verifies
/// once Redis is back).
async fn each_budget_fallback_applies_while_redis_is_down(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let secret = enrol(db, &store, ALICE, &clock).await;
    let down = |fallback| {
        let clock = clock.clone();
        async move {
            let cache: Arc<dyn CacheBackend> = Arc::new(RedisDown {
                local: MemoryCache::new(60, CacheMetrics::disabled()),
            });
            let limiter = GcraLimiter::new(cache, RedisEvictionPolicy::RequireNoEviction)
                .await
                .expect("checks pass")
                .with_clock(clock);
            SecondFactorBudget::new(
                limiter,
                GcraLimitConfig::new(NonZeroU64::new(60).expect("s"), NonZeroU32::MIN)
                    .expect("limit"),
                ReverseDns::new("com.example.test.mfa-login"),
                fallback,
            )
        }
    };

    clock.set(T0 + 2 * STEP);
    let code = code_at(&secret, clock.now());
    let refusing = down(GcraFallback::Refuse).await;
    let error = in_txn!(db, ALICE, |auth| store
        .verify_totp_in(&auth, &refusing, &code))
    .expect_err("Refuse admits nothing while Redis is down");
    assert!(
        matches!(
            error,
            MfaStoreError::Budget(SecondFactorBudgetError::NoDecision(
                aster_forge_cache::GcraError::Unavailable
            ))
        ),
        "{error:?}"
    );

    let local = down(GcraFallback::Local).await;
    assert_eq!(
        verify(db, &store, ALICE, &local, &code).await,
        SecondFactorOutcome::Accepted,
        "Local checks, and the refused attempt spent nothing"
    );
    assert!(
        matches!(
            verify(db, &store, ALICE, &local, &code).await,
            SecondFactorOutcome::Limited { .. }
        ),
        "the local bucket (burst 1) limits"
    );
    database.cleanup().await;
}

/// A clock that tells when the budget read it: the confirmation passed the budget and goes on
/// to lock the MFA row.
#[cfg(feature = "database-container-tests")]
struct AdmittedSignal {
    clock: Arc<TestClock>,
    admitted: Arc<tokio::sync::Notify>,
}

#[cfg(feature = "database-container-tests")]
impl Clock for AdmittedSignal {
    fn now(&self) -> DateTime<Utc> {
        self.admitted.notify_one();
        Clock::now(&*self.clock)
    }
}

/// D1: `confirm_totp_in` reads the clock after `lock_factor`. A confirmation that waits for the
/// MFA row lock while the enrolment expires (second 299 → 300 after staging) is `Rejected`;
/// without a wait, 299 s is `Accepted` (`enrolment_expires_exactly_at_300_seconds`). The clock
/// itself tells the two sides of the lock apart (`LockAwareClock`), so a store that read it
/// before the lock reads 299 while the lock is held: it is counted and would accept. It runs on
/// `PostgreSQL` and `MySQL`, where the confirmation waits on the row another transaction holds
/// `FOR UPDATE`, seen in their lock-wait views before the lock is released. Not on `SQLite`: there
/// the order is structural, since every write transaction takes the database's writer lock at
/// `BEGIN IMMEDIATE` (`aster_forge_db::transaction::begin`, #255), before the budget, the MFA lock or
/// the clock read can run, and `SQLite` exposes no lock wait a test could observe.
#[cfg(feature = "database-container-tests")]
async fn confirmation_reads_the_clock_after_the_lock_wait(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let staging = TestClock::at(T0);
    let store = ready_store(&database, staging.clone()).await;
    let db = &database.db;
    let enrollment = stage(db, &store, ALICE).await;
    let code = code_at(enrollment.secret_base32(), T0 + 299);

    let mut connections = database.independent_connections(2).await;
    let waiter = connections.pop().expect("waiter");
    let holder = connections.pop().expect("holder");
    let holding = hold_the_factor_lock(&holder).await;
    // 299 s after staging while the lock is held, 300 s once it is released.
    let clock = Arc::new(LockAwareClock::new(T0 + 299, T0 + 300));
    let waiting = ready_store(&database, clock.clone()).await;

    let admitted = Arc::new(tokio::sync::Notify::new());
    let limiter = GcraLimiter::new(memory(), RedisEvictionPolicy::RequireNoEviction)
        .await
        .expect("checks pass")
        .with_clock(Arc::new(AdmittedSignal {
            clock: staging,
            admitted: admitted.clone(),
        }));
    let budget = SecondFactorBudget::new(
        limiter,
        GcraLimitConfig::new(NonZeroU64::MIN, NonZeroU32::new(1_000).expect("burst"))
            .expect("limit"),
        ReverseDns::new("com.example.test.mfa-wait"),
        GcraFallback::Local,
    );
    let mut confirmation = tokio::spawn({
        let (store, waiter) = (waiting, waiter.clone());
        async move {
            in_txn!(&waiter, ALICE, |auth| store
                .confirm_totp_in(&auth, &budget, &code))
        }
    });
    tokio::select! {
        () = admitted.notified() => {}
        finished = &mut confirmation => panic!("the confirmation ended before its budget: {finished:?}"),
        () = tokio::time::sleep(Duration::from_secs(30)) => panic!("the confirmation never reached its budget"),
    }
    wait_until_blocked(&database, &clock).await;

    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let outcome = confirmation.await.expect("task").expect("confirm");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is not read while the lock is held"
    );
    assert_eq!(
        outcome,
        SecondFactorOutcome::Rejected,
        "the clock is read after the lock wait"
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    database.cleanup().await;
}

/// D1 for a first enrolment (#286): with no factor row to lock, the stage inserts an empty one and
/// reads the clock only once that insert holds the row. Another transaction holds an uncommitted
/// insert of the same row; the stage waits for it (seen in the lock-wait view), and its enrolment
/// expires 300 s after the time after the wait. Before #286 the stage found no row, read the clock
/// at once and inserted afterwards, so the wait came after the reading.
#[cfg(feature = "database-container-tests")]
async fn a_first_enrolment_reads_the_clock_after_its_insert(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = Arc::new(LockAwareClock::new(T0, T0 + 50));
    let store = ready_store(&database, clock.clone()).await;
    let mut connections = database.independent_connections(2).await;
    let waiter = connections.pop().expect("waiter");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin(&holder)
        .await
        .expect("begin");
    holding
        .execute_unprepared(&format!(
            "INSERT INTO {TOTP_TABLE} (account_id, updated_at) \
             VALUES ({ALICE}, '1970-01-01 00:00:00')"
        ))
        .await
        .expect("an uncommitted factor row");
    let staging = tokio::spawn({
        let (store, waiter) = (store.clone(), waiter.clone());
        async move {
            in_txn!(&waiter, ALICE, |auth| store
                .stage_totp_in(&auth, "Aster", "alice"))
        }
    });
    wait_until_blocked(&database, &clock).await;
    clock.release();
    aster_forge_db::transaction::rollback(holding)
        .await
        .expect("roll back");
    let enrollment = staging.await.expect("task").expect("stage");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is not read while the insert waits"
    );
    assert_eq!(
        enrollment.expires_at().timestamp(),
        T0 + 50 + 300,
        "the enrolment is dated after the wait"
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    database.cleanup().await;
}

/// Recovery codes need the clock, so the first ones lock an empty factor row (#286): it is no
/// TOTP factor or enrolment, for the status or for the removal.
async fn recovery_codes_alone_are_no_totp_factor(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let codes =
        in_txn!(db, ALICE, |auth| store.replace_recovery_codes_in(&auth, 2)).expect("codes");
    assert_eq!(codes.codes().len(), 2);
    assert_eq!(
        store.status(ALICE).await.expect("status"),
        MfaStatus {
            totp_enabled_at: None,
            totp_enrollment_staged: false,
            recovery_codes_remaining: 2
        }
    );
    assert_eq!(
        in_txn!(db, ALICE, |auth| store.delete_account_in(&auth)).expect("delete"),
        MfaRemoval {
            totp_factor: false,
            recovery_codes: 2
        }
    );
    stage(db, &store, BOB).await;
    assert_eq!(
        in_txn!(db, BOB, |auth| store.delete_account_in(&auth)).expect("delete"),
        MfaRemoval {
            totp_factor: true,
            recovery_codes: 0
        },
        "a staged enrolment counts"
    );
    database.cleanup().await;
}

/// Holds ALICE's MFA row lock on `holder`: `FOR UPDATE` in an open transaction.
#[cfg(feature = "database-container-tests")]
async fn hold_the_factor_lock(holder: &DatabaseConnection) -> sea_orm::DatabaseTransaction {
    let txn = aster_forge_db::transaction::begin(holder)
        .await
        .expect("begin");
    txn.execute_unprepared(&format!(
        "SELECT account_id FROM {TOTP_TABLE} WHERE account_id = {ALICE} FOR UPDATE"
    ))
    .await
    .expect("lock the row");
    txn
}

/// Returns once the confirmation, past its budget, is waiting for the row lock, as the server's
/// lock-wait view shows, or has read `clock` while the lock is held (a store reading the clock
/// before the lock, which the caller then reports).
#[cfg(feature = "database-container-tests")]
async fn wait_until_blocked(database: &TestDatabase, clock: &LockAwareClock) {
    for _ in 0..3_000 {
        if clock.reads_while_held() > 0 {
            return;
        }
        if database.lock_waiters().await > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the confirmation never waited for the row lock");
}

/// The columns MFA compares are byte-exact on every backend (`ddl::binary_key`, which on `MySQL`
/// is `utf8mb4_0900_bin` instead of the case-folding default): recovery-code hashes that differ
/// only in case or a trailing space are distinct rows under the unique index, and the
/// verification's `secret_envelope` and the confirmation's `pending_envelope` fences match only
/// the exact envelope.
async fn compared_columns_are_byte_exact(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let _store = ready_store(&database, TestClock::at(T0)).await;
    let db = &database.db;
    let at = "'2026-01-01 00:00:00'";
    for hash in ["abc", "ABC", "abc "] {
        execute(
            db,
            &format!(
                "INSERT INTO {RECOVERY_TABLE} (account_id, code_hash, used_at, created_at) \
                 VALUES ({ALICE}, '{hash}', NULL, {at})"
            ),
        )
        .await;
    }
    assert_eq!(
        count_rows(db, RECOVERY_TABLE, ALICE).await,
        3,
        "case and trailing space make distinct hashes"
    );

    execute(
        db,
        &format!(
            "INSERT INTO {TOTP_TABLE} (account_id, secret_envelope, pending_envelope, updated_at) \
             VALUES ({BOB}, 'Envelope', 'Envelope', {at})"
        ),
    )
    .await;
    for column in ["secret_envelope", "pending_envelope"] {
        for near in ["envelope", "Envelope "] {
            let fenced = db
                .execute_unprepared(&format!(
                    "UPDATE {TOTP_TABLE} SET last_used_step = 1 \
                     WHERE account_id = {BOB} AND {column} = '{near}'"
                ))
                .await
                .expect("fenced update");
            assert_eq!(
                fenced.rows_affected(),
                0,
                "{column}: {near:?} is another envelope"
            );
        }
    }
    database.cleanup().await;
}

/// The verification spends a step only of the secret it checked the code against: its
/// conditional update is bound to the envelope read under the lock. A code that matched the old
/// secret, when that secret was replaced between the read and the update, is `Rejected` and
/// spends nothing (an update bound only to the account and step would accept it). Runs on every
/// backend: the verification pauses after matching the code (`mfa_totp.verify.matched`), and the
/// replacement runs in its own transaction, between the two statements.
async fn the_spent_step_is_bound_to_the_secret_read(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = TestClock::at(T0);
    let store = ready_store(&database, clock.clone()).await;
    let db = &database.db;
    let budget = ample().await;
    adopt_fixed(db, &store, ALICE).await;
    let at = T0 + 2 * STEP;
    clock.set(at);
    let code = raw_code_at(FIXED, at);
    let scenario = aster_forge_db::interleave::Scenario::new();
    let matched = scenario.arm("mfa_totp.verify.matched").expect("arm");
    let verifying = scenario.spawn("verify", {
        let (db, store) = (db.clone(), store.clone());
        async move {
            with_auth_transaction(&db, async |auth| {
                let auth = auth.account_locked(ALICE).advance::<Mfa>();
                let replace = async {
                    let paused = matched.reached().await.expect("the code matched");
                    auth.transaction()
                        .execute_unprepared(&format!(
                            "UPDATE {TOTP_TABLE} SET secret_envelope = 'replaced' \
                             WHERE account_id = {ALICE}"
                        ))
                        .await
                        .expect("replace the secret");
                    paused.release();
                };
                let (outcome, ()) =
                    tokio::join!(store.verify_totp_in(&auth, &budget, &code), replace);
                outcome
            })
            .await
        }
    });
    let outcome = verifying.join().await.expect("join").expect("verify");
    assert_eq!(
        outcome,
        SecondFactorOutcome::Rejected,
        "a code of the replaced secret"
    );
    let spent: Option<i64> = db
        .query_one_raw(Statement::from_string(
            database.backend(),
            format!("SELECT last_used_step FROM {TOTP_TABLE} WHERE account_id = {ALICE}"),
        ))
        .await
        .expect("read")
        .expect("one row")
        .try_get_by_index(0)
        .expect("step");
    assert_eq!(spent, None, "no step of the new secret was spent");
    database.cleanup().await;
}

// --- Backends ----------------------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_mfa_set_makes_the_store_ready(backend).await;
    without_the_mfa_domain_the_store_names_both_tables(backend).await;
    the_auth_and_mfa_domains_extend_together(backend).await;
    totp_window_edges_and_replay(backend).await;
    shared_digits_are_not_accepted_again_when_the_window_moves(backend).await;
    enrolment_expires_exactly_at_300_seconds(backend).await;
    re_enrolment_replaces_the_secret_only_when_confirmed(backend).await;
    secrets_are_bound_to_their_account_and_slot(backend).await;
    key_rotation_reseals_on_acceptance(backend).await;
    concurrent_verifications_of_one_code_have_one_winner(backend).await;
    a_product_secret_is_adopted(backend).await;
    an_adopted_secret_keeps_the_product_replay_state(backend).await;
    invalid_labels_write_nothing(backend).await;
    timestamps_stay_in_the_stored_range(backend).await;
    recovery_codes_are_single_use_and_per_account(backend).await;
    recovery_code_counts_are_1_to_32(backend).await;
    concurrent_recovery_code_use_has_one_winner(backend).await;
    deleting_an_account_removes_its_factors_only(backend).await;
    recovery_codes_alone_are_no_totp_factor(backend).await;
    a_rolled_back_check_spends_nothing(backend).await;
    with_auth_transaction_commits_or_rolls_back(backend).await;
    an_exhausted_budget_never_touches_the_store(backend).await;
    a_full_budget_map_is_not_admitted(backend).await;
    a_failed_write_rolls_back_its_earlier_writes(backend).await;
    each_budget_fallback_applies_while_redis_is_down(backend).await;
    // D1, the clock read after the lock wait, runs on PostgreSQL and MySQL only (see
    // `confirmation_reads_the_clock_after_the_lock_wait`): on SQLite the order is structural.
    compared_columns_are_byte_exact(backend).await;
    the_spent_step_is_bound_to_the_secret_read(backend).await;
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
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_mfa() {
    contract(Backend::MySql).await;
    confirmation_reads_the_clock_after_the_lock_wait(Backend::MySql).await;
    a_first_enrolment_reads_the_clock_after_its_insert(Backend::MySql).await;
}
