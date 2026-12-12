//! The verification cooldown (allowance slot) table through the public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). The table is created only by the
//! auth domain's migrations, through `run_product_migrations`. A hand-set clock throughout.
//!
//! - **Startup contract**: the set declares both auth tables, reruns are no-ops, and without it
//!   the store refuses to connect naming the table.
//! - **Decisions**: `t0 + period - 1` refuses with one second left and `t0 + period` starts; a
//!   refusal never extends a cooldown; a changed period is another window; the end at
//!   microsecond precision; a clock stepping back an hour waits at most the period; a rollback
//!   leaves no cooldown; purposes and subjects are independent; addresses cool down without an
//!   account and are never stored; account subjects need their account held; several subjects
//!   start all or nothing; the clock's range.
//! - **Concurrency**: one winner among concurrent starts; starts of the same subjects in
//!   opposite orders queue instead of deadlocking (a pause point between the row locks); the
//!   clock read after a lock wait (D1, `PostgreSQL` and `MySQL`, the wait seen in the lock-wait
//!   view).
//! - **Allowances**: `count` per `period` in each window; all or nothing across windows and
//!   subjects, a refusal moving no slot; windows shared by period; counts changed; clearing;
//!   requester-and-address pairs; the clock read after the last slot's lock (D1, `PostgreSQL`
//!   and `MySQL`); multi-window takes in opposite orders queue; `clear_in` and the upkeep beside
//!   a take neither deadlock nor (the upkeep) wait (`PostgreSQL` and `MySQL`).
//! - **Cleanup**: bounded deletion of free slots, the placeholders included; D6 error texts.

use aster_forge_auth::verification::ExpiredRows as _;
use aster_forge_db::ExecuteSql as _;
mod account_support;
mod database_support;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use account_support::{hold, seed_accounts};
use aster_forge_auth::accounts::AccountStore;
use aster_forge_auth::stage::Cooldown;
use aster_forge_auth::verification::VERIFICATION_DOMAIN;
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceDecision, AllowanceWindow, CooldownField, CooldownKey,
    CooldownPeriod, CooldownStore, CooldownStoreError, CooldownSubject, VerificationFieldProblem,
    VerificationPurpose, VerificationSubject,
};
use aster_forge_auth::{AccountId, AuthConnection};
use aster_forge_crypto::MasterKey;
#[cfg(feature = "database-container-tests")]
use aster_forge_db::DatabaseErrorKind;
use aster_forge_db::schema::{ForgeReady, ForgeStore, SchemaGap};
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::clock::LockAwareClock;
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, ForgeMigrationsError, run_product_migrations};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimeSource;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};
use database_support::{Backend, NoProduct, independent_connections, lock};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement};
use sea_orm_migration::prelude::SchemaManager;

const TABLE: &str = "aster_forge_auth_verification_cooldowns";
const TOKEN_TABLE: &str = "aster_forge_auth_verification_tokens";
/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;
/// 9999-12-31T23:59:59Z, the last second every backend stores.
const STORED_MAX: i64 = 253_402_300_799;
const ALICE: AccountId = AccountId::new(7);
const BOB: AccountId = AccountId::new(8);
const RESET: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.test.password-reset"));
const EMAIL_CHANGE: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.test.email-change"));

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

fn period(secs: u32) -> CooldownPeriod {
    CooldownPeriod::try_from(u64::from(secs)).expect("period")
}

fn cooling(secs: u64) -> AllowanceDecision {
    AllowanceDecision::UsedUp {
        retry_after: Duration::from_secs(secs),
    }
}

fn key() -> CooldownKey {
    CooldownKey::derive(
        &MasterKey::new("k".repeat(16) + &"0123456789abcdef".repeat(2)).expect("master key"),
    )
}

fn address(input: &str) -> NormalizedEmail {
    NormalizedEmail::parse(input).expect("address")
}

fn flow(index: u16) -> VerificationSubject {
    let mut digest = [0_u8; 32];
    digest[..2].copy_from_slice(&index.to_be_bytes());
    VerificationSubject::flow(&digest)
}

/// The product startup with the auth domain extended, its stores reading `clock`.
async fn migrate(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new()
            .extend(aster_forge_auth::accounts::migrations())
            .extend(aster_forge_auth::verification::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock),
    )
    .await
}

/// The store over a migrated database, reading `clock` (each call migrates again, which finds
/// nothing to run, so a test can have stores on several clocks).
async fn ready_store(db: &DatabaseConnection, clock: Arc<dyn TimeSource>) -> CooldownStore {
    let ready = migrate(db, clock).await.expect("migrate");
    seed_accounts(db, &[ALICE, BOB, AccountId::new(70)]).await;
    CooldownStore::connect(&ready, key()).expect("store")
}

/// The account store a transaction locks its account with, on the system clock (the cooldown
/// store's clock decides; the lock's reading is not used). Migrating again finds nothing to run.
async fn accounts_of(db: &DatabaseConnection) -> AccountStore {
    let ready = migrate(db, Arc::new(aster_forge_utils::time::SystemClock))
        .await
        .expect("migrate");
    AccountStore::connect(&ready, ()).expect("account store")
}

type Outcome<T> = Result<T, CooldownStoreError>;

/// One take of `allowance` in its own auth transaction, holding `holder`'s account (locked
/// first) or none. `Ok` commits.
async fn take_holding(
    db: &DatabaseConnection,
    store: &CooldownStore,
    holder: Option<AccountId>,
    purpose: &VerificationPurpose,
    subjects: &[CooldownSubject<'_>],
    allowance: &Allowance,
) -> Outcome<AllowanceDecision> {
    // Only a held account needs the account store: anonymous races stay as tight as they were.
    let accounts = match holder {
        Some(account) => Some((accounts_of(db).await, account)),
        None => None,
    };
    with_transaction(&AuthConnection::new(db), async |auth| {
        if let Some((accounts, account)) = &accounts {
            let held = hold(accounts, auth, *account).await.advance::<Cooldown>();
            store
                .try_take_in(held.auth(), purpose, subjects, allowance)
                .await
        } else {
            let cooling = auth.advance::<Cooldown>();
            store
                .try_take_in(&cooling, purpose, subjects, allowance)
                .await
        }
    })
    .await
}

/// One take of a plain cooldown (one per `period`), as [`take_holding`].
async fn start_holding(
    db: &DatabaseConnection,
    store: &CooldownStore,
    holder: Option<AccountId>,
    purpose: &VerificationPurpose,
    subjects: &[CooldownSubject<'_>],
    period: CooldownPeriod,
) -> Outcome<AllowanceDecision> {
    let allowance = Allowance::one_per(period);
    take_holding(db, store, holder, purpose, subjects, &allowance).await
}

/// One anonymous take of a plain cooldown (no account held).
async fn start(
    db: &DatabaseConnection,
    store: &CooldownStore,
    purpose: &VerificationPurpose,
    subjects: &[CooldownSubject<'_>],
    period: CooldownPeriod,
) -> AllowanceDecision {
    start_holding(db, store, None, purpose, subjects, period)
        .await
        .expect("start")
}

/// One anonymous take of `allowance`.
async fn take(
    db: &DatabaseConnection,
    store: &CooldownStore,
    purpose: &VerificationPurpose,
    subjects: &[CooldownSubject<'_>],
    allowance: &Allowance,
) -> AllowanceDecision {
    take_holding(db, store, None, purpose, subjects, allowance)
        .await
        .expect("take")
}

/// An allowance of `(count, period seconds)` windows.
fn allowance(windows: &[(u64, u64)]) -> Allowance {
    let windows: Vec<AllowanceWindow> = windows
        .iter()
        .map(|&(count, secs)| {
            AllowanceWindow::new(
                AllowanceCount::try_from(count).expect("count"),
                CooldownPeriod::try_from(secs).expect("period"),
            )
        })
        .collect();
    Allowance::new(&windows).expect("allowance")
}

/// When the one slot of a plain cooldown is free again, `None` before any take (the
/// test-support read, which lists taken slots).
async fn ends(
    store: &CooldownStore,
    purpose: &VerificationPurpose,
    subject: CooldownSubject<'_>,
) -> Option<DateTime<Utc>> {
    store
        .slots(purpose, subject)
        .await
        .expect("slots")
        .first()
        .map(|slot| slot.available_at)
}

/// The account subject of a transaction holding `account`.
async fn account_subject(db: &DatabaseConnection, account: AccountId) -> VerificationSubject {
    let accounts = accounts_of(db).await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        VerificationSubject::account_of(hold(&accounts, auth, account).await.auth())
    })
    .await
    .expect("subject")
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

/// Every text column of every row.
async fn stored_text(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT purpose, subject_digest FROM {TABLE}"),
    ))
    .await
    .expect("select")
    .iter()
    .flat_map(|row| (0..2).map(|index| row.try_get_by_index::<String>(index).expect("text")))
    .collect()
}

/// The rows whose cooldown ended by `seconds`.
async fn ended_by(db: &DatabaseConnection, seconds: i64) -> i64 {
    let backend = db.get_database_backend();
    let placeholder = if backend == DatabaseBackend::Postgres {
        "$1"
    } else {
        "?"
    };
    db.query_one_raw(Statement::from_sql_and_values(
        backend,
        format!("SELECT COUNT(*) FROM {TABLE} WHERE available_at <= {placeholder}"),
        [chrono::DateTime::from_timestamp(seconds, 0)
            .expect("time")
            .into()],
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index::<i64>(0)
    .expect("count")
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

// --- Startup contract ---------------------------------------------------------------------------

// --- Decisions ----------------------------------------------------------------------------------

// --- Concurrency --------------------------------------------------------------------------------

// --- Cleanup ------------------------------------------------------------------------------------

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    // First: every later case takes plain cooldowns, which a take beyond the count would also
    // let through, before this case's own check of the count.
    a_window_admits_its_count_per_period(backend).await;
    the_set_makes_the_store_ready(backend).await;
    a_cooldown_refuses_until_the_period_ends(backend).await;
    a_changed_period_is_another_window(backend).await;
    a_cooldown_ends_exactly_at_the_microsecond(backend).await;
    a_clock_stepping_back_waits_at_most_the_period(backend).await;
    a_rollback_leaves_no_cooldown(backend).await;
    purposes_and_subjects_are_independent(backend).await;
    addresses_cool_down_without_an_account_and_are_never_stored(backend).await;
    account_subjects_need_their_account_held(backend).await;
    several_subjects_start_all_or_nothing(backend).await;
    the_clock_stays_within_what_backends_store(backend).await;
    concurrent_starts_have_one_winner(backend).await;
    overlapping_starts_in_opposite_orders_queue(backend).await;
    separate_starts_in_one_order_queue(backend).await;
    // D1, the clock read after the lock wait, runs on PostgreSQL and MySQL only (see
    // `the_clock_is_read_after_the_lock`): on SQLite the order is structural.
    delete_expired_honours_the_limit(backend).await;
    deleting_an_account_removes_its_cooldowns(backend).await;
    a_restart_during_cleanup_survives_clock_skew(backend).await;
    database_errors_hide_driver_text(backend).await;
    find_reads_when_a_cooldown_ends(backend).await;
    every_window_needs_a_free_slot(backend).await;
    every_subject_needs_a_free_slot(backend).await;
    windows_of_one_period_share_their_slots(backend).await;
    a_changed_count_keeps_the_taken_slots(backend).await;
    clearing_frees_a_purpose_for_its_subjects(backend).await;
    pairs_limit_one_requester_to_one_address(backend).await;
    the_upkeep_deletes_free_slots(backend).await;
    multi_window_takes_in_opposite_orders_queue(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_cooldowns() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_cooldowns() {
    contract(Backend::Postgres).await;
    the_clock_is_read_after_the_lock(Backend::Postgres).await;
    the_clock_is_read_after_the_last_slot_lock(Backend::Postgres).await;
    clearing_and_taking_the_same_addresses_queue(Backend::Postgres).await;
    the_upkeep_skips_what_a_take_holds(Backend::Postgres).await;
    separate_starts_in_opposite_orders_can_deadlock(Backend::Postgres).await;
    an_account_deletion_holds_no_other_accounts_slots(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_cooldowns() {
    contract(Backend::MySql).await;
    the_clock_is_read_after_the_lock(Backend::MySql).await;
    the_clock_is_read_after_the_last_slot_lock(Backend::MySql).await;
    clearing_and_taking_the_same_addresses_queue(Backend::MySql).await;
    the_upkeep_skips_what_a_take_holds(Backend::MySql).await;
    separate_starts_in_opposite_orders_can_deadlock(Backend::MySql).await;
    an_account_deletion_holds_no_other_accounts_slots(Backend::MySql).await;
}

#[path = "cooldown/allowances.rs"]
mod allowances;
#[path = "cooldown/cleanup.rs"]
mod cleanup;
#[path = "cooldown/contention.rs"]
mod contention;
#[path = "cooldown/ordering.rs"]
mod ordering;
#[path = "cooldown/periods.rs"]
mod periods;
#[path = "cooldown/snapshots.rs"]
mod snapshots;
#[path = "cooldown/subjects.rs"]
mod subjects;

#[cfg(feature = "database-container-tests")]
use allowances::the_clock_is_read_after_the_last_slot_lock;
use allowances::{
    a_changed_count_keeps_the_taken_slots, a_window_admits_its_count_per_period,
    clearing_frees_a_purpose_for_its_subjects, every_subject_needs_a_free_slot,
    every_window_needs_a_free_slot, pairs_limit_one_requester_to_one_address,
    the_upkeep_deletes_free_slots, windows_of_one_period_share_their_slots,
};
#[cfg(feature = "database-container-tests")]
use cleanup::an_account_deletion_holds_no_other_accounts_slots;
use cleanup::{
    a_restart_during_cleanup_survives_clock_skew, database_errors_hide_driver_text,
    delete_expired_honours_the_limit, deleting_an_account_removes_its_cooldowns,
};
use contention::multi_window_takes_in_opposite_orders_queue;
#[cfg(feature = "database-container-tests")]
use contention::{
    clearing_and_taking_the_same_addresses_queue, the_upkeep_skips_what_a_take_holds,
};
use ordering::{
    concurrent_starts_have_one_winner, overlapping_starts_in_opposite_orders_queue,
    separate_starts_in_one_order_queue,
};
#[cfg(feature = "database-container-tests")]
use ordering::{separate_starts_in_opposite_orders_can_deadlock, the_clock_is_read_after_the_lock};
use periods::{
    a_changed_period_is_another_window, a_clock_stepping_back_waits_at_most_the_period,
    a_cooldown_ends_exactly_at_the_microsecond, a_cooldown_refuses_until_the_period_ends,
    a_rollback_leaves_no_cooldown, the_set_makes_the_store_ready,
};
use snapshots::find_reads_when_a_cooldown_ends;
use subjects::{
    account_subjects_need_their_account_held,
    addresses_cool_down_without_an_account_and_are_never_stored,
    purposes_and_subjects_are_independent, several_subjects_start_all_or_nothing,
    the_clock_stays_within_what_backends_store,
};
