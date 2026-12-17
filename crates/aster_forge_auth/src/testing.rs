//! Test support: the backends the crate's database tests run on (one empty
//! `aster_forge_test::database::TestDatabase` per call, a file-backed `SQLite` database or one
//! database on the shared `PostgreSQL` and `MySQL` test containers with
//! `database-container-tests`), the migrated stores, the accounts identities belong to, and
//! hand-set clocks.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

#[cfg(feature = "external")]
use std::sync::Arc;

use crate::accounts::{AccountLock, AccountStore, Held};
use crate::stage::{NoAccount, Open};
use crate::{ACCOUNTS_TABLE, AccountId, AccountPublicId, AuthTxn};
use aster_forge_db_migration::MigrationLockOptions;
use aster_forge_test::database::TestDatabase;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, Value};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

// The external sign-in tests' migrated stores and hand-set clocks (feature `external`).
#[cfg(feature = "external")]
use crate::external::store::{ExternalAuthFlowStore, ExternalIdentityStore};
#[cfg(feature = "external")]
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
#[cfg(feature = "external")]
use aster_forge_db_migration::{ForgeMigrations, ForgeMigrationsError, run_product_migrations};
#[cfg(feature = "external")]
use aster_forge_utils::time::TimeSource;

mod backend_tests;
pub(crate) use backend_tests::backend_tests;

/// The backends a scenario runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    Sqlite,
    #[cfg(feature = "database-container-tests")]
    Postgres,
    #[cfg(feature = "database-container-tests")]
    MySql,
}

impl Backend {
    /// An empty database on this backend and its main pool ([`TestDatabase::connect`]). Close
    /// the pool (and any other) before [`TestDatabase::cleanup`] drops the database.
    /// On `SQLite` the pool is a single connection, as the stores' writer pool is in a product.
    pub(crate) async fn open(self) -> (TestDatabase, DatabaseConnection) {
        let database = match self {
            Self::Sqlite => TestDatabase::sqlite("auth-store-tables"),
            #[cfg(feature = "database-container-tests")]
            Self::Postgres => TestDatabase::postgres(suite(), "stores").await,
            #[cfg(feature = "database-container-tests")]
            Self::MySql => TestDatabase::mysql(suite(), "stores").await,
        };
        let db = database.connect().await;
        (database, db)
    }
}

#[cfg(feature = "database-container-tests")]
fn suite() -> &'static aster_forge_test::suite::TestContainerSuite {
    static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
        std::sync::OnceLock::new();
    SUITE
        .get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("aster-forge-auth-stores"))
}

/// `n` connections for transactions that race. On `PostgreSQL` and `MySQL` they are
/// [`independent_connections`], so the transactions really run at once and wait on row locks,
/// and a test observes a contender's wait through its session
/// (`aster_forge_db::testing::lock_wait::Session::of`). On `SQLite` they share `db`, the one-connection
/// writer pool, as the stores' writer does in a product, so the transactions run one after
/// another.
#[cfg(feature = "external")]
pub(crate) async fn racing_connections(
    database: &TestDatabase,
    db: &DatabaseConnection,
    n: usize,
) -> Vec<DatabaseConnection> {
    if db.get_database_backend() != DatabaseBackend::Sqlite {
        return independent_connections(database, n).await;
    }
    let mut connections = Vec::with_capacity(n);
    for _ in 0..n {
        db.ping().await.expect("the shared writer pool");
        connections.push(db.clone());
    }
    connections
}

/// `n` independent pools of exactly one connection each on `database`: on `SQLite` each is its
/// own writer pool on the same file, as two product processes would open it: through Forge's own
/// opener, with its WAL, busy timeout and foreign keys, not sqlx's defaults.
pub(crate) async fn independent_connections(
    database: &TestDatabase,
    n: usize,
) -> Vec<DatabaseConnection> {
    let config = aster_forge_db::DatabaseConfigInput {
        pool_size: 1,
        ..Default::default()
    }
    .resolve(database.url())
    .expect("the test database's URL");
    let mut connections = Vec::with_capacity(n);
    for _ in 0..n {
        let opened = config.opener().open().await.expect("a one-connection pool");
        connections.push(opened.writer().clone());
    }
    connections
}

/// A product without migrations of its own.
pub(crate) struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// The migration lock of one run, its own: `MySQL`'s lock (`GET_LOCK`) is one per server, so a
/// shared name would make the cases' migrations, each on its own database, wait for each other.
pub(crate) fn lock() -> MigrationLockOptions {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let run = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    MigrationLockOptions::new(format!(
        "aster-forge-auth-store-test-{}-{run}",
        std::process::id()
    ))
}

/// The product startup with the external auth domain extended, its stores reading `clock`.
#[cfg(feature = "external")]
pub(crate) async fn migrate(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new()
            .extend(crate::accounts::migrations())
            .extend(crate::external::store::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock),
    )
    .await
}

/// The account ids most scenarios name, and the users the legacy rows reference.
#[cfg(feature = "external")]
pub(crate) const ACCOUNTS: std::ops::RangeInclusive<i64> = 1..=9;

/// A live account for each of `ids` that has no row yet, written with its id as the account
/// import writes it (`user<id>`), so the identities' key to the account table holds.
pub(crate) async fn seed_accounts(
    db: &impl ConnectionTrait,
    ids: impl IntoIterator<Item = i64>,
) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let at = DateTime::from_timestamp(1_700_000_000, 0).unwrap_or(DateTime::<Utc>::MIN_UTC);
    for id in ids {
        let exists = db
            .query_one_raw(Statement::from_string(
                backend,
                format!("SELECT id FROM {ACCOUNTS_TABLE} WHERE id = {id}"),
            ))
            .await?
            .is_some();
        if exists {
            continue;
        }
        let placeholders = (1..=10)
            .map(|index| match backend {
                DatabaseBackend::Postgres => format!("${index}"),
                _ => "?".to_owned(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let values: [Value; 10] = [
            id.into(),
            AccountPublicId::generate().to_string().into(),
            format!("user{id}").into(),
            format!("user{id}@example.com").into(),
            "assumed".into(),
            "active".into(),
            false.into(),
            1_i64.into(),
            at.into(),
            at.into(),
        ];
        db.execute_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "INSERT INTO {ACCOUNTS_TABLE} (id, public_id, username, email, email_standing, \
                 status, must_change_password, session_version, created_at, updated_at) \
                 VALUES ({placeholders})"
            ),
            values,
        ))
        .await?;
    }
    Ok(())
}

/// The account store a transaction locks its account with, on the system clock (the stores' own
/// clocks decide; the lock's reading is not used). Migrating again finds nothing to run.
#[cfg(feature = "external")]
pub(crate) async fn accounts_of(db: &DatabaseConnection) -> AccountStore {
    let ready = migrate(db, Arc::new(aster_forge_utils::time::SystemClock))
        .await
        .expect("migrate");
    AccountStore::connect(&ready, ()).expect("account store")
}

/// `account`, locked through the account store as the first statement of the transaction: the
/// witness the identity store's writes take.
pub(crate) async fn hold<'t>(
    accounts: &AccountStore,
    auth: AuthTxn<'t, Open, NoAccount>,
    account: AccountId,
) -> Held<'t> {
    match accounts.lock(auth, account).await.expect("lock") {
        AccountLock::Held(held) => held,
        AccountLock::NotFound => panic!("account {account} is not seeded"),
    }
}

/// Both stores over a migrated database, reading `clock` (each call migrates again, which finds
/// nothing to run, so a test can have stores on several clocks).
#[cfg(feature = "external")]
pub(crate) async fn stores(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
) -> (ExternalIdentityStore, ExternalAuthFlowStore) {
    let ready = migrate(db, clock).await.expect("migrate");
    seed_accounts(db, ACCOUNTS).await.expect("accounts");
    (
        ExternalIdentityStore::connect(&ready, ()).expect("identity store"),
        ExternalAuthFlowStore::connect(&ready, ()).expect("flow store"),
    )
}

/// `seconds` since the Unix epoch, which every test time here is.
#[cfg(feature = "external")]
fn unix(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// A clock set by hand in whole Unix seconds, over utils' `ManualClock` (#219): the tests count
/// seconds, the stores read microseconds.
#[cfg(feature = "external")]
pub(crate) struct SecondsClock(aster_forge_utils::time::ManualClock);

#[cfg(feature = "external")]
impl SecondsClock {
    pub(crate) fn at(seconds: i64) -> Arc<Self> {
        Arc::new(Self(aster_forge_utils::time::ManualClock::new(unix(
            seconds,
        ))))
    }

    pub(crate) fn set(&self, seconds: i64) {
        self.0.set(unix(seconds));
    }

    /// Moves the clock by `micros` microseconds, backwards for a negative value.
    pub(crate) fn advance_micros(&self, micros: i64) {
        self.0.advance(chrono::TimeDelta::microseconds(micros));
    }
}

#[cfg(feature = "external")]
impl TimeSource for SecondsClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test time source that delegates to ManualClock"
    )]
    fn now(&self) -> DateTime<Utc> {
        self.0.now()
    }
}
