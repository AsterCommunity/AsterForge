//! The verification cooldown table through the public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). The table is created only by the
//! auth domain's migrations, through `run_product_migrations`. A hand-set clock throughout.
//!
//! - **Startup contract**: the set declares both auth tables, reruns are no-ops, and without it
//!   the store refuses to connect naming the table.
//! - **Decisions**: `t0 + period - 1` refuses with one second left and `t0 + period` starts; a
//!   refusal never extends a cooldown; `retry_after` stays within the period; the end at
//!   microsecond precision; a clock stepping back an hour waits at most the period; a rollback
//!   leaves no cooldown; purposes and subjects are independent; addresses cool down without an
//!   account and are never stored; account subjects need their account held; several subjects
//!   start all or nothing; the clock's range.
//! - **Concurrency**: one winner among concurrent starts; starts of the same subjects in
//!   opposite orders queue instead of deadlocking (a pause point between the row locks); the
//!   clock read after a lock wait (D1, `PostgreSQL` and `MySQL`, the wait seen in the lock-wait
//!   view).
//! - **Cleanup**: bounded deletion of ended cooldowns; D6 error texts.

mod database_support;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_auth::stage::Cooldown;
use aster_forge_auth::verification::{
    CooldownDecision, CooldownField, CooldownKey, CooldownPeriod, CooldownStore,
    CooldownStoreError, CooldownSubject, VerificationFieldProblem, VerificationPurpose,
    VerificationSubject,
};
use aster_forge_auth::{AccountId, DOMAIN, with_auth_transaction};
use aster_forge_crypto::MasterKey;
#[cfg(feature = "database-container-tests")]
use aster_forge_db::DatabaseErrorKind;
use aster_forge_db::interleave::Scenario;
use aster_forge_db::schema::{ForgeReady, ForgeStore, ReverseDns, SchemaGap};
use aster_forge_db_migration::{ForgeMigrations, ForgeMigrationsError, run_product_migrations};
use aster_forge_utils::time::Clock;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};
#[cfg(feature = "database-container-tests")]
use database_support::LockAwareClock;
use database_support::{Backend, NoProduct, TestDatabase, lock};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement};
use sea_orm_migration::prelude::SchemaManager;
use sha2::{Digest as _, Sha256};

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

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        self.0.now()
    }
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

fn period(secs: u32) -> CooldownPeriod {
    CooldownPeriod::from_secs(secs).expect("period")
}

fn cooling(secs: u64) -> CooldownDecision {
    CooldownDecision::CoolingDown {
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

/// The product startup with the auth domain extended.
async fn migrate(db: &DatabaseConnection) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(aster_forge_auth::verification::migrations()),
        &lock(),
    )
    .await
}

async fn ready_store(database: &TestDatabase) -> CooldownStore {
    let ready = migrate(&database.db).await.expect("migrate");
    CooldownStore::connect_with(&ready, key()).expect("store")
}

type Outcome<T> = Result<T, CooldownStoreError>;

/// One start in its own `with_auth_transaction` call, holding `holder`'s account (the product's
/// account lock is omitted: Forge has no account table) or none. `Ok` commits.
async fn start_holding(
    db: &DatabaseConnection,
    store: &CooldownStore,
    clock: &dyn Clock,
    holder: Option<AccountId>,
    purpose: &VerificationPurpose,
    subjects: &[CooldownSubject<'_>],
    period: CooldownPeriod,
) -> Outcome<CooldownDecision> {
    with_auth_transaction(db, async |auth| {
        if let Some(account) = holder {
            let cooling = auth.account_locked(account).advance::<Cooldown>();
            store
                .try_start_in(&cooling, clock, purpose, subjects, period)
                .await
        } else {
            let cooling = auth.advance::<Cooldown>();
            store
                .try_start_in(&cooling, clock, purpose, subjects, period)
                .await
        }
    })
    .await
}

/// One anonymous start (no account held).
async fn start(
    db: &DatabaseConnection,
    store: &CooldownStore,
    clock: &dyn Clock,
    purpose: &VerificationPurpose,
    subjects: &[CooldownSubject<'_>],
    period: CooldownPeriod,
) -> CooldownDecision {
    start_holding(db, store, clock, None, purpose, subjects, period)
        .await
        .expect("start")
}

/// The account subject of a transaction holding `account`.
async fn account_subject(db: &DatabaseConnection, account: AccountId) -> VerificationSubject {
    with_auth_transaction(db, async |auth| {
        VerificationSubject::account_of(&auth.account_locked(account))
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
async fn ended_by(database: &TestDatabase, seconds: i64) -> i64 {
    let backend = database.backend();
    let placeholder = if backend == DatabaseBackend::Postgres {
        "$1"
    } else {
        "?"
    };
    database
        .db
        .query_one_raw(Statement::from_sql_and_values(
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

/// The set creates both auth tables, the store connects, and a rerun changes nothing. Without the
/// set the store refuses to connect, naming its table and the domain, and nothing is created.
async fn the_set_makes_the_store_ready(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = CooldownStore::connect_with(&ready, key()).expect_err("not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.auth`'s migrations"),
        "{error}"
    );
    assert!(!has_table(&database.db, TABLE).await);

    let ready = migrate(&database.db).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::schema::TableSpec::table)
            .collect::<Vec<_>>(),
        [TOKEN_TABLE, TABLE]
    );
    assert_eq!(<CooldownStore as ForgeStore>::DOMAIN, DOMAIN);
    let store = CooldownStore::connect_with(&ready, key()).expect("store");
    let alice = address("alice@example.com");
    let clock = ManualClock::at(T0);
    let subjects = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(&database.db, &store, &*clock, &RESET, &subjects, period(60)).await,
        CooldownDecision::Started
    );
    let rerun = migrate(&database.db).await.expect("rerun");
    let store = CooldownStore::connect_with(&rerun, key()).expect("store again");
    assert_eq!(
        start(&database.db, &store, &*clock, &RESET, &subjects, period(60)).await,
        cooling(60),
        "the rerun kept the data"
    );
    database.cleanup().await;
}

// --- Decisions ----------------------------------------------------------------------------------

/// Started at `t0` with a 60-second period: refused with 59 seconds left at `t0 + 1` and one
/// second left at `t0 + 59`, started again at `t0 + 60`. The refusals did not move the end: the
/// second cooldown ends at `t0 + 120`, not 60 seconds after the last refusal.
async fn a_cooldown_refuses_until_the_period_ends(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let clock = ManualClock::at(T0);
    let decide = async |at: i64| {
        clock.set(at);
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await
    };
    assert_eq!(decide(T0).await, CooldownDecision::Started);
    assert_eq!(decide(T0).await, cooling(60));
    assert_eq!(decide(T0 + 1).await, cooling(59));
    assert_eq!(decide(T0 + 59).await, cooling(1), "t0 + period - 1");
    assert_eq!(
        decide(T0 + 60).await,
        CooldownDecision::Started,
        "t0 + period"
    );
    assert_eq!(decide(T0 + 90).await, cooling(30));
    assert_eq!(
        decide(T0 + 119).await,
        cooling(1),
        "the refusals did not extend it"
    );
    assert_eq!(decide(T0 + 120).await, CooldownDecision::Started);
    assert_eq!(row_count(db).await, 1);
    database.cleanup().await;
}

/// `retry_after` never exceeds the caller's period: after the period shrinks (a configuration
/// change) the answer is capped at the new period, while the stored end stays.
async fn retry_after_stays_within_the_period(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let clock = ManualClock::at(T0);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(600)).await,
        CooldownDecision::Started
    );
    clock.set(T0 + 1);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(10)).await,
        cooling(10)
    );
    clock.set(T0 + 599);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(10)).await,
        cooling(1)
    );
    clock.set(T0 + 600);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(10)).await,
        CooldownDecision::Started
    );
    database.cleanup().await;
}

/// Readings carry microseconds (#219): a cooldown started at `t0 + 0.5 s` refuses one
/// microsecond before `t0 + 60.5 s`, with the wait rounded up to one second, and starts exactly
/// at it.
async fn a_cooldown_ends_exactly_at_the_microsecond(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let clock = ManualClock::at(T0);
    clock.advance_micros(500_000);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await,
        CooldownDecision::Started
    );
    clock.advance_micros(59_400_000);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await,
        cooling(1),
        "0.6 s left rounds up"
    );
    clock.advance_micros(599_999);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await,
        cooling(1),
        "one microsecond left"
    );
    clock.advance_micros(1);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await,
        CooldownDecision::Started,
        "exactly at the end"
    );
    database.cleanup().await;
}

/// The wall clock steps back an hour after a start (#219): the stored end is now more than the
/// period away, but the refusal still asks for at most the period, and nothing panics or wraps.
/// The cooldown ends when the clock reaches the stored end again.
async fn a_clock_stepping_back_waits_at_most_the_period(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let clock = ManualClock::at(T0);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await,
        CooldownDecision::Started
    );
    clock.advance(-3_600);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await,
        cooling(60),
        "an hour behind: clamped to the period"
    );
    clock.set(T0 + 59);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await,
        cooling(1)
    );
    clock.set(T0 + 60);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await,
        CooldownDecision::Started
    );
    database.cleanup().await;
}

/// A start whose transaction rolls back (the send failed) leaves no cooldown.
async fn a_rollback_leaves_no_cooldown(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let clock = ManualClock::at(T0);
    let rolled_back: Result<(), aster_forge_db::DbError> =
        with_auth_transaction(db, async |auth| {
            let cooling = auth.advance::<Cooldown>();
            let decision = store
                .try_start_in(&cooling, &*clock, &RESET, &subjects, period(60))
                .await
                .expect("start");
            assert_eq!(decision, CooldownDecision::Started);
            Err(DbErr::Custom("the send failed".into()).into())
        })
        .await;
    assert!(rolled_back.is_err());
    assert_eq!(row_count(db).await, 0);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &subjects, period(60)).await,
        CooldownDecision::Started
    );
    database.cleanup().await;
}

/// A cooldown is per purpose and subject: another purpose, another address, an account or a
/// flow are not cooling down.
async fn purposes_and_subjects_are_independent(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let alice = address("alice@example.com");
    let bob = address("bob@example.com");
    let alice_account = account_subject(db, ALICE).await;
    let bob_account = account_subject(db, BOB).await;
    let flow = flow(1);
    let alice_address = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(db, &store, &*clock, &RESET, &alice_address, period(60)).await,
        CooldownDecision::Started
    );
    assert_eq!(
        start(
            db,
            &store,
            &*clock,
            &EMAIL_CHANGE,
            &alice_address,
            period(60)
        )
        .await,
        CooldownDecision::Started,
        "another purpose"
    );
    for subject in [
        CooldownSubject::Address(&bob),
        CooldownSubject::Subject(&flow),
    ] {
        assert_eq!(
            start(db, &store, &*clock, &RESET, &[subject], period(60)).await,
            CooldownDecision::Started,
            "{subject:?}"
        );
    }
    for (account, subject) in [(ALICE, &alice_account), (BOB, &bob_account)] {
        assert_eq!(
            start_holding(
                db,
                &store,
                &*clock,
                Some(account),
                &RESET,
                &[CooldownSubject::Subject(subject)],
                period(60)
            )
            .await
            .expect("start"),
            CooldownDecision::Started
        );
    }
    assert_eq!(
        start(db, &store, &*clock, &RESET, &alice_address, period(60)).await,
        cooling(60),
        "the first one still runs"
    );
    assert_eq!(row_count(db).await, 6);
    database.cleanup().await;
}

/// An address cools down in an anonymous transaction, every spelling of it alike, and the table
/// holds only its keyed digest: no address bytes, and not its plain SHA-256.
async fn addresses_cool_down_without_an_account_and_are_never_stored(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let spelled = address("  Alice@Example.COM");
    let canonical = address("alice@example.com");
    assert_eq!(
        start(
            db,
            &store,
            &*clock,
            &RESET,
            &[CooldownSubject::Address(&spelled)],
            period(60)
        )
        .await,
        CooldownDecision::Started
    );
    assert_eq!(
        start(
            db,
            &store,
            &*clock,
            &RESET,
            &[CooldownSubject::Address(&canonical)],
            period(60)
        )
        .await,
        cooling(60),
        "one address, one cooldown"
    );
    let stored = stored_text(db).await;
    let digest = &stored[1];
    assert_eq!(digest.len(), 64);
    assert!(
        digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    let unkeyed = |text: &str| aster_forge_crypto::bytes_to_hex(&Sha256::digest(text.as_bytes()));
    for text in &stored {
        for leaked in ["alice", "example", "@"] {
            assert!(!text.contains(leaked), "{leaked} in {text}");
        }
        assert_ne!(text, &unkeyed("address:alice@example.com"));
        assert_ne!(text, &unkeyed("alice@example.com"));
    }
    database.cleanup().await;
}

/// An account subject starts only in a transaction holding that account: another account or
/// none is `AccountNotHeld`, and nothing is written.
async fn account_subjects_need_their_account_held(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let alice = account_subject(db, ALICE).await;
    let other = address("other@example.com");
    for holder in [Some(BOB), None] {
        let refused = start_holding(
            db,
            &store,
            &*clock,
            holder,
            &RESET,
            &[
                CooldownSubject::Address(&other),
                CooldownSubject::Subject(&alice),
            ],
            period(60),
        )
        .await;
        assert!(
            matches!(refused, Err(CooldownStoreError::AccountNotHeld)),
            "{holder:?}: {refused:?}"
        );
    }
    assert_eq!(row_count(db).await, 0, "nothing was written");
    assert_eq!(
        start_holding(
            db,
            &store,
            &*clock,
            Some(ALICE),
            &RESET,
            &[CooldownSubject::Subject(&alice)],
            period(60)
        )
        .await
        .expect("start"),
        CooldownDecision::Started
    );
    database.cleanup().await;
}

/// Several subjects start together or not at all: one cooling subject refuses the start with
/// the longest wait, and the others stay free. A subject listed twice counts once; no subjects
/// is refused.
async fn several_subjects_start_all_or_nothing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let a = address("a@example.com");
    let b = address("b@example.com");
    let c = address("c@example.com");
    let flow = flow(1);
    let a_and_flow = [
        CooldownSubject::Address(&a),
        CooldownSubject::Subject(&flow),
    ];
    assert_eq!(
        start(db, &store, &*clock, &RESET, &a_and_flow, period(60)).await,
        CooldownDecision::Started
    );
    clock.set(T0 + 20);
    assert_eq!(
        start(
            db,
            &store,
            &*clock,
            &RESET,
            &[CooldownSubject::Address(&b)],
            period(60)
        )
        .await,
        CooldownDecision::Started
    );
    clock.set(T0 + 30);
    assert_eq!(
        start(
            db,
            &store,
            &*clock,
            &RESET,
            &[
                CooldownSubject::Address(&c),
                CooldownSubject::Address(&a),
                CooldownSubject::Address(&b)
            ],
            period(60)
        )
        .await,
        cooling(50),
        "the longest wait: b ends at t0 + 80"
    );
    // The refusal started nothing: c is free; its row is a placeholder whose cooldown ended at
    // the epoch.
    assert_eq!(row_count(db).await, 4);
    assert_eq!(
        store
            .delete_expired(&*clock, NonZeroU32::new(10).expect("limit"))
            .await
            .expect("delete"),
        1,
        "only the placeholder ended"
    );
    assert_eq!(
        start(
            db,
            &store,
            &*clock,
            &RESET,
            &[CooldownSubject::Address(&c)],
            period(60)
        )
        .await,
        CooldownDecision::Started
    );
    clock.set(T0 + 60);
    let twice = [CooldownSubject::Address(&a), CooldownSubject::Address(&a)];
    assert_eq!(
        start(db, &store, &*clock, &RESET, &twice, period(60)).await,
        CooldownDecision::Started
    );
    clock.set(T0 + 61);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &a_and_flow, period(60)).await,
        cooling(59),
        "a restarted at t0 + 60; the flow had ended"
    );
    let empty = start_holding(db, &store, &*clock, None, &RESET, &[], period(60)).await;
    assert!(
        matches!(
            empty,
            Err(CooldownStoreError::InvalidEntry {
                field: CooldownField::Subjects,
                problem: VerificationFieldProblem::Empty
            })
        ),
        "{empty:?}"
    );
    database.cleanup().await;
}

/// A clock before the epoch, or one whose cooldown would end after 9999-12-31, is `Clock`, and
/// nothing is started; a cooldown ending exactly at the last storable second starts.
async fn the_clock_stays_within_what_backends_store(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let a = address("a@example.com");
    let b = address("b@example.com");
    let refused = start_holding(
        db,
        &store,
        &*ManualClock::at(-1),
        None,
        &RESET,
        &[CooldownSubject::Address(&a)],
        period(60),
    )
    .await;
    assert!(
        matches!(refused, Err(CooldownStoreError::Clock)),
        "{refused:?}"
    );
    assert_eq!(
        start(
            db,
            &store,
            &*ManualClock::at(STORED_MAX - 60),
            &RESET,
            &[CooldownSubject::Address(&a)],
            period(60)
        )
        .await,
        CooldownDecision::Started
    );
    let refused = start_holding(
        db,
        &store,
        &*ManualClock::at(STORED_MAX - 59),
        None,
        &RESET,
        &[CooldownSubject::Address(&b)],
        period(60),
    )
    .await;
    assert!(
        matches!(refused, Err(CooldownStoreError::Clock)),
        "{refused:?}"
    );
    assert_eq!(row_count(db).await, 1, "the refusals rolled back");
    database.cleanup().await;
}

// --- Concurrency --------------------------------------------------------------------------------

/// Eight starts for one address, each on its own connection after a barrier: exactly one
/// starts, the others refuse, and none fails (on `SQLite` they wait for the write lock).
async fn concurrent_starts_have_one_winner(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = database
        .independent_connections(8)
        .await
        .into_iter()
        .map(|db| {
            let (store, clock, barrier) = (store.clone(), clock.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                let alice = address("alice@example.com");
                let decision = start_holding(
                    &db,
                    &store,
                    &*clock,
                    None,
                    &RESET,
                    &[CooldownSubject::Address(&alice)],
                    period(60),
                )
                .await;
                db.close().await.expect("close");
                decision
            })
        })
        .collect();
    let mut started = 0;
    for task in tasks {
        let decision = task.await.expect("task").expect("no contender fails");
        if decision == CooldownDecision::Started {
            started += 1;
        } else {
            assert_eq!(decision, cooling(60));
        }
    }
    assert_eq!(started, 1, "exactly one start");
    assert_eq!(row_count(&database.db).await, 1);
    database.cleanup().await;
}

/// Returns once `task` waits for a row lock, seen in the backend's lock-wait view; panics if it
/// finishes instead or never waits. `SQLite` serializes write transactions on its database lock,
/// so it has no row-lock wait to observe and returns at once. Without the container backends only
/// `SQLite` runs, so the callers skip it.
#[cfg(feature = "database-container-tests")]
async fn wait_for_lock(database: &TestDatabase, task: &impl Fn() -> bool) {
    if database.backend() == DatabaseBackend::Sqlite {
        return;
    }
    for _ in 0..3_000 {
        if database.lock_waiters().await > 0 {
            return;
        }
        assert!(
            !task(),
            "the contender finished without waiting for the lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the contender never waited for the row lock");
}

/// Two starts of the same two subjects, listed in opposite orders, queue instead of
/// deadlocking: the first pauses after locking its first row, the second (listed the other way)
/// then waits for that same row, because both lock in digest order. Without the order the
/// second would lock the other row first, and the first would deadlock on it once released.
async fn overlapping_starts_in_opposite_orders_queue(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    let mut connections = database.independent_connections(2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_cooldowns.locked").expect("arm");

    let spawn = |label: &str, db: DatabaseConnection, reversed: bool| {
        let (store, clock) = (store.clone(), clock.clone());
        scenario.spawn(label, async move {
            let a = address("a@example.com");
            let flow = flow(1);
            let mut subjects = vec![
                CooldownSubject::Address(&a),
                CooldownSubject::Subject(&flow),
            ];
            if reversed {
                subjects.reverse();
            }
            let decision =
                start_holding(&db, &store, &*clock, None, &RESET, &subjects, period(60)).await;
            db.close().await.expect("close");
            decision
        })
    };
    let first = spawn("first", connections.remove(0), false);
    let first_holds = locked
        .reached()
        .await
        .expect("the first holds its first row");
    // The first's second row and both of the second's go through.
    locked.pass(3);
    let second = spawn("second", connections.remove(0), true);
    #[cfg(feature = "database-container-tests")]
    wait_for_lock(&database, &|| second.is_finished()).await;
    first_holds.release();
    assert_eq!(
        first.join().await.expect("first").expect("no deadlock"),
        CooldownDecision::Started
    );
    assert_eq!(
        second.join().await.expect("second").expect("no deadlock"),
        cooling(60)
    );
    database.cleanup().await;
}

/// Two separate starts in one transaction on `db`: flow `first`'s cooldown, then flow `second`'s.
/// The digest order covers one call only, so these lock in call order.
async fn start_in_two_calls(
    db: DatabaseConnection,
    store: CooldownStore,
    clock: Arc<ManualClock>,
    first: u16,
    second: u16,
) -> Outcome<[CooldownDecision; 2]> {
    let (first, second) = (flow(first), flow(second));
    let decided = with_auth_transaction(&db, async |auth| {
        let cooling = auth.advance::<Cooldown>();
        let mut decisions = [CooldownDecision::Started; 2];
        for (decision, subject) in decisions.iter_mut().zip([&first, &second]) {
            *decision = store
                .try_start_in(
                    &cooling,
                    &*clock,
                    &RESET,
                    &[CooldownSubject::Subject(subject)],
                    period(60),
                )
                .await?;
        }
        Ok(decisions)
    })
    .await;
    db.close().await.expect("close");
    decided
}

/// The documented rule for separate starts in one transaction: when every transaction makes them
/// in the same order, they queue. The first transaction pauses holding flow 1's row (its first
/// call); the second, also starting with flow 1, waits for it (seen in the lock-wait view on
/// `PostgreSQL` and `MySQL`); both finish, and the second finds both cooldowns running.
async fn separate_starts_in_one_order_queue(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    let mut connections = database.independent_connections(2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_cooldowns.locked").expect("arm");
    let first = scenario.spawn(
        "first",
        start_in_two_calls(connections.remove(0), store.clone(), clock.clone(), 1, 2),
    );
    let first_holds = locked.reached().await.expect("the first holds flow 1");
    // The first's flow 2 and both of the second's rows go through.
    locked.pass(3);
    let second = scenario.spawn(
        "second",
        start_in_two_calls(connections.remove(0), store.clone(), clock.clone(), 1, 2),
    );
    #[cfg(feature = "database-container-tests")]
    wait_for_lock(&database, &|| second.is_finished()).await;
    first_holds.release();
    assert_eq!(
        first.join().await.expect("first").expect("no deadlock"),
        [CooldownDecision::Started; 2]
    );
    assert_eq!(
        second.join().await.expect("second").expect("no deadlock"),
        [cooling(60), cooling(60)]
    );
    database.cleanup().await;
}

/// The documented limit (`PostgreSQL` and `MySQL`): the digest order covers one call, so two
/// transactions that make separate starts over the same rows in opposite orders can deadlock.
/// The first holds flow 1 (paused), the second locks flow 2 and then waits for flow 1; released,
/// the first waits for flow 2. The database aborts exactly one: its start fails with
/// `CooldownStoreError::Database`, a retryable `Deadlock`, and the other finishes. `SQLite`
/// serializes write transactions (`BEGIN IMMEDIATE`) and cannot deadlock here.
#[cfg(feature = "database-container-tests")]
async fn separate_starts_in_opposite_orders_can_deadlock(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    let mut connections = database.independent_connections(2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_cooldowns.locked").expect("arm");
    let first = scenario.spawn(
        "first",
        start_in_two_calls(connections.remove(0), store.clone(), clock.clone(), 1, 2),
    );
    let first_holds = locked.reached().await.expect("the first holds flow 1");
    // The second's flow 2, and the survivor's last row, go through.
    locked.pass(3);
    let second = scenario.spawn(
        "second",
        start_in_two_calls(connections.remove(0), store.clone(), clock.clone(), 2, 1),
    );
    wait_for_lock(&database, &|| second.is_finished()).await;
    first_holds.release();
    let outcomes = [
        first.join().await.expect("first"),
        second.join().await.expect("second"),
    ];
    let deadlocked = outcomes
        .iter()
        .filter(|outcome| {
            matches!(outcome, Err(CooldownStoreError::Database(error))
                if error.database_error_kind() == Some(DatabaseErrorKind::Deadlock)
                    && error.is_retryable())
        })
        .count();
    assert_eq!(
        deadlocked, 1,
        "exactly one aborted as a deadlock: {outcomes:?}"
    );
    assert!(
        outcomes
            .iter()
            .any(|outcome| matches!(outcome, Ok(decisions) if *decisions == [CooldownDecision::Started; 2])),
        "the other finished: {outcomes:?}"
    );
    database.cleanup().await;
}

/// D1 (`PostgreSQL` and `MySQL`): a start that waited for the row lock decides at the time after
/// the wait. Another transaction holds the row `FOR UPDATE`; the start waits for it, seen in the
/// lock-wait view. The clock reads `t0 + 30` (still cooling) while the lock is held and
/// `t0 + 67` once it is released (`LockAwareClock`): the start succeeds and its cooldown ends
/// 60 seconds after `t0 + 67`, and no read happened while the lock was held. `SQLite` has no row
/// lock to wait on: its write transactions begin `IMMEDIATE` (#255), so a transaction holds the
/// writer lock before any read and the clock read after the locks is structurally after every
/// other writer.
#[cfg(feature = "database-container-tests")]
async fn the_clock_is_read_after_the_lock(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let alice = address("alice@example.com");
    assert_eq!(
        start(
            &database.db,
            &store,
            &*ManualClock::at(T0),
            &RESET,
            &[CooldownSubject::Address(&alice)],
            period(60)
        )
        .await,
        CooldownDecision::Started
    );
    let mut connections = database.independent_connections(2).await;
    let waiter = connections.pop().expect("waiter");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin(&holder)
        .await
        .expect("begin");
    holding
        .execute_unprepared(&format!("SELECT purpose FROM {TABLE} FOR UPDATE"))
        .await
        .expect("lock the row");
    let clock = Arc::new(LockAwareClock::new(T0 + 30, T0 + 67));
    let (task_store, task_clock) = (store.clone(), clock.clone());
    let starting = tokio::spawn(async move {
        let alice = address("alice@example.com");
        let decision = start_holding(
            &waiter,
            &task_store,
            &*task_clock,
            None,
            &RESET,
            &[CooldownSubject::Address(&alice)],
            period(60),
        )
        .await;
        waiter.close().await.expect("close");
        decision
    });
    // Until the start waits for the lock, or reads the clock while it is held (reported below);
    // never either is a failure, before the lock is released.
    let mut observed = false;
    for _ in 0..3_000 {
        if clock.reads_while_held() > 0 || database.lock_waiters().await > 0 {
            observed = true;
            break;
        }
        assert!(
            !starting.is_finished(),
            "the start finished without waiting for the lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(observed, "the start never waited for the row lock");
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let decision = starting.await.expect("task").expect("start");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is not read while the lock is held"
    );
    assert_eq!(
        decision,
        CooldownDecision::Started,
        "the clock is read after the lock wait"
    );
    assert_eq!(
        start(
            &database.db,
            &store,
            &*ManualClock::at(T0 + 67 + 59),
            &RESET,
            &[CooldownSubject::Address(&alice)],
            period(60)
        )
        .await,
        cooling(1),
        "the cooldown runs from the time after the wait"
    );
    holder.close().await.expect("close");
    database.cleanup().await;
}

// --- Cleanup ------------------------------------------------------------------------------------

/// `delete_expired` deletes at most `limit` ended cooldowns, oldest first, across its batches of
/// 256, and never a running one.
async fn delete_expired_honours_the_limit(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    // 260 cooldowns (one per flow, started a second apart) that end, and one that runs.
    for index in 0..260 {
        let flow = flow(index);
        assert_eq!(
            start(
                db,
                &store,
                &*clock,
                &RESET,
                &[CooldownSubject::Subject(&flow)],
                period(10)
            )
            .await,
            CooldownDecision::Started
        );
        clock.advance(1);
    }
    let alice = address("alice@example.com");
    let running = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(db, &store, &*clock, &RESET, &running, period(60)).await,
        CooldownDecision::Started
    );
    clock.set(T0 + 259 + 10);
    let limit = |n| NonZeroU32::new(n).expect("limit");
    assert_eq!(
        store
            .delete_expired(&*clock, limit(2))
            .await
            .expect("delete"),
        2
    );
    // The two oldest went (ending at t0 + 10 and t0 + 11): the third flow's is the oldest left.
    assert_eq!(ended_by(&database, T0 + 11).await, 0);
    assert_eq!(ended_by(&database, T0 + 12).await, 1);
    assert_eq!(
        store
            .delete_expired(&*clock, limit(257))
            .await
            .expect("delete"),
        257,
        "more than one batch"
    );
    assert_eq!(
        store
            .delete_expired(&*clock, limit(1000))
            .await
            .expect("delete"),
        1,
        "the last ended row; the running ones stay"
    );
    assert_eq!(row_count(db).await, 1);
    assert_eq!(
        start(db, &store, &*clock, &RESET, &running, period(60)).await,
        cooling(51),
        "still running"
    );
    database.cleanup().await;
}

/// A cooldown restarted between `delete_expired`'s select and its delete survives, even when the
/// restarting instance's clock lags the cleanup's by more than the period (so the new end is
/// still before the cleanup's `now`): the delete is fenced on the `available_at` it selected.
async fn a_restart_during_cleanup_survives_clock_skew(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(
            db,
            &store,
            &*ManualClock::at(T0),
            &RESET,
            &subjects,
            period(10)
        )
        .await,
        CooldownDecision::Started
    );
    let scenario = Scenario::new();
    let selected = scenario
        .arm("verification_cleanup.expired_selected")
        .expect("arm");
    let cleanup_store = store.clone();
    let cleanup = scenario.spawn("cleanup", async move {
        cleanup_store
            .delete_expired(
                &*ManualClock::at(T0 + 100),
                NonZeroU32::new(10).expect("limit"),
            )
            .await
    });
    let cleanup_paused = selected
        .reached()
        .await
        .expect("the cleanup selected the row");
    // Another instance, its clock 50 seconds behind the cleanup's, restarts the cooldown: it
    // ends at t0 + 60, before the cleanup's now (t0 + 100).
    assert_eq!(
        start(
            db,
            &store,
            &*ManualClock::at(T0 + 50),
            &RESET,
            &subjects,
            period(10)
        )
        .await,
        CooldownDecision::Started
    );
    cleanup_paused.release();
    assert_eq!(
        cleanup.join().await.expect("cleanup").expect("delete"),
        0,
        "the restarted row is not the one it selected"
    );
    assert_eq!(
        start(
            db,
            &store,
            &*ManualClock::at(T0 + 55),
            &RESET,
            &subjects,
            period(10)
        )
        .await,
        cooling(5),
        "the restarted cooldown still runs"
    );
    database.cleanup().await;
}

/// D6: with the table dropped at runtime, a database error's `Display` has no driver text and its
/// `source()` is the classified `DbError`.
async fn database_errors_hide_driver_text(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    database
        .db
        .execute_unprepared(&format!("DROP TABLE {TABLE}"))
        .await
        .expect("drop");
    let alice = address("alice@example.com");
    let errors = [
        start_holding(
            &database.db,
            &store,
            &*clock,
            None,
            &RESET,
            &[CooldownSubject::Address(&alice)],
            period(60),
        )
        .await
        .expect_err("no table"),
        store
            .delete_expired(&*clock, NonZeroU32::new(1).expect("limit"))
            .await
            .expect_err("no table"),
    ];
    for error in errors {
        assert_eq!(error.to_string(), "the cooldown database operation failed");
        let source = std::error::Error::source(&error).expect("source");
        assert!(source.downcast_ref::<aster_forge_db::DbError>().is_some());
    }
    database.cleanup().await;
}

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_set_makes_the_store_ready(backend).await;
    a_cooldown_refuses_until_the_period_ends(backend).await;
    retry_after_stays_within_the_period(backend).await;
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
    a_restart_during_cleanup_survives_clock_skew(backend).await;
    database_errors_hide_driver_text(backend).await;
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
    separate_starts_in_opposite_orders_can_deadlock(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_cooldowns() {
    contract(Backend::MySql).await;
    the_clock_is_read_after_the_lock(Backend::MySql).await;
    separate_starts_in_opposite_orders_can_deadlock(Backend::MySql).await;
}
