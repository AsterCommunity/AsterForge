//! D1 for the rows the config store inserts (#286): an upsert of a new key, and each seed, read
//! the clock only once their insert holds the row. Another transaction holds an uncommitted
//! insert of the same key, so the store's insert waits for it (the server shows the session
//! waiting) while the clock reads `T0`; the clock then moves on to `T0 + 50` and the holder rolls
//! back. Before the fix the upsert read the clock before its insert, and the seeding read it once
//! before its loop, so a row whose insert waited was dated before the wait. `PostgreSQL` and
//! `MySQL` only, like [`super::interleavings`]: on `SQLite` a writer waits at its `BEGIN
//! IMMEDIATE`, before any reading.

use std::sync::Arc;

use aster_forge_config::system::{SystemConfigStore, SystemConfigStoreConfig};
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db::testing::clock::LockAwareClock;
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::transaction;
use aster_forge_utils::time::{ManualClock, TimeSource};
use chrono::{DateTime, Utc};
use sea_orm::{DatabaseConnection, DatabaseTransaction};

use super::common::{Backend, migrate_config, second_connection};
use super::{COORDINATION_TIMEOUT, SEED_CONFIG, seed_checked, seed_value, upsert};
use aster_forge_test::database::TestDatabase;

/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;

pub(super) async fn inserted_rows(backend: Backend) {
    an_upsert_dates_its_insert_after_the_wait(backend).await;
    seeding_dates_each_insert_after_its_own_wait(backend).await;
    a_missing_system_value_is_dated_after_the_wait(backend).await;
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

/// `config`'s store over `db`'s migrated set, reading `clock`.
async fn store_on(
    db: &DatabaseConnection,
    config: SystemConfigStoreConfig,
    clock: Arc<dyn TimeSource>,
) -> SystemConfigStore {
    let ready = migrate_config(db, aster_forge_db::clock::Clock::new(clock))
        .await
        .expect("migrate");
    SystemConfigStore::connect(&ready, config).expect("store")
}

/// An open transaction on a connection of its own that inserted `key` and has not committed.
async fn hold_an_insert(
    database: &TestDatabase,
    key: &str,
) -> (DatabaseConnection, DatabaseTransaction) {
    let holder = second_connection(database).await;
    let store = store_on(&holder, SEED_CONFIG, Arc::new(ManualClock::new(at(T0)))).await;
    let txn = transaction::begin_write(&holder).await.expect("begin");
    store
        .upsert_in(&txn, upsert(&seed_value(key, "held")))
        .await
        .expect("the held insert");
    (holder, txn)
}

/// An upsert of a key another transaction is inserting waits for that insert, then inserts the
/// key itself and dates it after the wait.
async fn an_upsert_dates_its_insert_after_the_wait(backend: Backend) {
    let (database, db) = backend.open().await;
    let waiter = second_connection(&database).await;
    let session = Session::of(&waiter)
        .await
        .expect("session")
        .expect("a server session");
    let clock = Arc::new(LockAwareClock::new(T0, T0 + 50));
    let store = store_on(&waiter, SEED_CONFIG, clock.clone()).await;
    let (holder, holding) = hold_an_insert(&database, "custom.inserted").await;
    let mut upserting = tokio::spawn(async move {
        transaction::with_transaction(&waiter, async |txn| {
            store
                .upsert_in(txn, upsert(&seed_value("custom.inserted", "waited")))
                .await
        })
        .await
    });
    wait_for_lock_waiter(
        &db,
        &[session],
        &mut upserting,
        "the upsert did not wait for the held insert",
    )
    .await;
    clock.release();
    transaction::rollback(holding).await.expect("roll back");
    let entry = tokio::time::timeout(COORDINATION_TIMEOUT, upserting)
        .await
        .expect("the upsert finishes")
        .expect("task")
        .expect("upsert");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is not read while the insert waits"
    );
    assert_eq!(entry.value, "waited");
    assert_eq!(entry.updated_at, at(T0 + 50), "dated after the wait");
    holder.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `ensure_system_value_if_missing` of a key another transaction is inserting waits for that
/// insert, then inserts the key itself and dates it after the wait.
async fn a_missing_system_value_is_dated_after_the_wait(backend: Backend) {
    let (database, db) = backend.open().await;
    let waiter = second_connection(&database).await;
    let session = Session::of(&waiter)
        .await
        .expect("session")
        .expect("a server session");
    let clock = Arc::new(LockAwareClock::new(T0, T0 + 50));
    let store = store_on(&waiter, SEED_CONFIG, clock.clone()).await;
    let (holder, holding) = hold_an_insert(&database, "site_name").await;
    let ensuring_store = store.clone();
    let mut ensuring = tokio::spawn(async move {
        ensuring_store
            .ensure_system_value_if_missing(&seed_checked("site_name", "waited"))
            .await
    });
    wait_for_lock_waiter(
        &db,
        &[session],
        &mut ensuring,
        "the insert did not wait for the held insert",
    )
    .await;
    clock.release();
    transaction::rollback(holding).await.expect("roll back");
    let seeded = tokio::time::timeout(COORDINATION_TIMEOUT, ensuring)
        .await
        .expect("the insert finishes")
        .expect("task")
        .expect("ensure");
    assert_eq!(seeded, aster_forge_config::system::Seeded::Inserted);
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is not read while the insert waits"
    );
    let entry = store.find("site_name").await.expect("find").expect("row");
    assert_eq!(entry.value, "waited");
    assert_eq!(entry.updated_at, at(T0 + 50), "dated after the wait");
    holder.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Seeding reads the clock for each seed after that seed's insert: the first seed inserts at
/// once and is dated `T0`; the second waits for another transaction's insert of its key and is
/// dated after the wait.
async fn seeding_dates_each_insert_after_its_own_wait(backend: Backend) {
    let (database, db) = backend.open().await;
    let waiter = second_connection(&database).await;
    let session = Session::of(&waiter)
        .await
        .expect("session")
        .expect("a server session");
    let clock = Arc::new(LockAwareClock::new(T0, T0 + 50));
    let store = store_on(&waiter, SEED_CONFIG, clock.clone()).await;
    let (holder, holding) = hold_an_insert(&database, "site_secret").await;
    let seeding_store = store.clone();
    let mut seeding = tokio::spawn(async move { seeding_store.ensure_defaults().await });
    wait_for_lock_waiter(
        &db,
        &[session],
        &mut seeding,
        "the seeding did not wait for the held insert",
    )
    .await;
    clock.release();
    transaction::rollback(holding).await.expect("roll back");
    let report = tokio::time::timeout(COORDINATION_TIMEOUT, seeding)
        .await
        .expect("the seeding finishes")
        .expect("task")
        .expect("seed");
    assert_eq!(report.inserted, 2);
    assert_eq!(
        clock.reads_while_held(),
        1,
        "only the first seed, which did not wait, read the clock before the release"
    );
    let dated = |key: &'static str| {
        let store = store.clone();
        async move {
            store
                .find(key)
                .await
                .expect("find")
                .expect("seeded")
                .updated_at
        }
    };
    assert_eq!(dated("site_name").await, at(T0), "inserted without a wait");
    assert_eq!(
        dated("site_secret").await,
        at(T0 + 50),
        "dated after its own wait"
    );
    holder.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
