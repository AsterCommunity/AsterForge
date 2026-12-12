//! Store tests on `SQLite`, over the table the domain's migrations create, through the inherent
//! methods (the stored row is read through the crate-private entity). The startup contract and
//! the facade run on every backend in `tests/scheduled_task_table.rs`.

use std::sync::Arc;

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use sea_orm::{ConnectOptions, Database, DatabaseConnection, EntityTrait};

use aster_forge_db::schema::ForgeStore;
use aster_forge_runtime::FencedWrite;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

use super::{
    Entity, Model, ScheduledTaskDbStore, ScheduledTaskField, ScheduledTaskFieldProblem,
    ScheduledTaskStoreError,
};
use crate::scheduled::schedule::ScheduledTaskStore;
use crate::{
    ScheduledRunOutcome, ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRenewal,
    ScheduledTaskClaimRequest, ScheduledTaskCompletion, ScheduledTaskEnsured, ScheduledTaskKey,
    ScheduledTaskName,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::ManualClock;

static KEY: ScheduledTaskKey = ScheduledTaskKey::new(
    ReverseDns::new("com.astercosm.yggdrasil"),
    ScheduledTaskName::new("audit-cleanup"),
);

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// A store and the clock set on the `ForgeReady` it was connected from. Every call reads the
/// clock, so a test sets it to the time the call happens at ([`Tasks::at`]).
#[derive(Clone)]
struct Tasks {
    store: ScheduledTaskDbStore,
    clock: ManualClock,
}

impl Tasks {
    /// The store, its clock set to `at`.
    fn at(&self, at: DateTime<Utc>) -> &ScheduledTaskDbStore {
        self.clock.set(at);
        &self.store
    }
}

impl std::ops::Deref for Tasks {
    type Target = ScheduledTaskDbStore;

    fn deref(&self) -> &ScheduledTaskDbStore {
        &self.store
    }
}

/// One in-memory `SQLite` database (a single connection, so every handle sees it) migrated by
/// this domain's entries, and the store connected from the result with a [`ManualClock`].
async fn sqlite_store() -> Tasks {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options)
        .await
        .expect("sqlite memory database should connect");
    store_on(&db).await
}

async fn store_on(db: &DatabaseConnection) -> Tasks {
    let clock = ManualClock::new(Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap());
    let ready = run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-tasks-store-test"),
        aster_forge_db::clock::Clock::new(Arc::new(clock.clone())),
    )
    .await
    .expect("the tasks migrations run");
    let store = ScheduledTaskDbStore::connect(&ready, ()).expect("the store connects");
    Tasks { store, clock }
}

/// The stored catalog row of [`KEY`].
async fn stored_task(store: &ScheduledTaskDbStore) -> Model {
    Entity::find_by_id(KEY.id())
        .one(&store.db)
        .await
        .expect("the task row should load")
        .expect("the task row should exist")
}

fn entry() -> ScheduledTaskCatalogEntry<'static> {
    ScheduledTaskCatalogEntry {
        key: &KEY,
        display_name: "Audit cleanup",
    }
}

/// An idle run of `claim` that finished at `finished_at` (and started then), due again
/// `interval` after the store's reading.
fn completion(
    claim: ScheduledTaskClaim,
    finished_at: DateTime<Utc>,
    interval: std::time::Duration,
) -> ScheduledTaskCompletion {
    ScheduledTaskCompletion {
        claim,
        outcome: ScheduledRunOutcome::Idle,
        started_at: finished_at,
        finished_at,
        interval,
    }
}

/// The runtime id of test owner `name`: `runtime-`, the hex of `name`'s bytes, zero-padded to 32
/// digits (names up to 16 bytes), so distinct names are distinct ids.
fn owner(name: &str) -> aster_forge_utils::id::RuntimeId {
    let hex: String = name
        .bytes()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect();
    assert!(hex.len() <= 32, "test owner name too long: {name}");
    aster_forge_utils::id::RuntimeId::parse(&format!("runtime-{hex:0<32}"))
        .expect("a valid runtime id")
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

mod claims;
mod ensure;
mod renewal;
mod status;
