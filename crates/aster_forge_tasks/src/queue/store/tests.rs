//! The task store on every backend (`SQLite` always; `PostgreSQL` and `MySQL` with
//! `database-container-tests`), over the tables the domain's migrations create. The stored row is
//! read through the crate-private entity.
//!
//! - **Enqueue** (`enqueue`): a pending task due at once, the dedupe key, validation, the ensure
//!   matrix.
//! - **Executor** (`executor`): every event through `apply_in`, its columns, its refusals with
//!   the row unchanged, and the product transaction's fence.
//! - **Claims** (`claims`): due order, the local and cluster quotas, reclaims, namespaces and
//!   kinds.
//! - **Retention** (`purge`), **reads** (`reads`) and the **legacy import** (`import`).
//! - **The candidate walk** (`walk`) over a namespace's tasks, and the **quarantine**
//!   (`quarantine`) of rows the driver cannot read, and the reconcile's recheck and count.
//! - **Races** (`races`, `PostgreSQL` and `MySQL`): two claims under one cluster quota, and a
//!   heartbeat against a cancellation, ordered by the row and lane locks.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::large_futures,
    reason = "test code: a panic fails the test, and each backend runs the scenarios in order"
)]

use std::sync::Arc;

use aster_forge_db::clock::TxnClock;
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::ManualClock;
use chrono::{DateTime, TimeZone, Utc};
use sea_orm::{DatabaseConnection, DatabaseTransaction, EntityTrait as _};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

use super::TaskStore;
use super::apply::TaskChange;
use super::claim::LaneClaim;
use super::enqueue::NewTaskRow;
use super::entity::task::{Entity, Model};
use super::query::{self, TaskListing};
use super::row::{StoredTask, UndecodableTask};
use crate::ProcessingToken;
use crate::queue::ensure::TaskEnqueueOutcome;

mod claims;
mod consumers;
mod enqueue;
mod executor;
mod finish;
mod import;
mod purge;
mod quarantine;
mod queue_api;
mod queue_handle;
#[cfg(feature = "database-container-tests")]
mod races;
mod reads;
mod run_columns;
mod upkeep;
mod walk;

/// The namespace the tests queue in.
const NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.forge.test");
/// Another product's namespace, sharing the tables.
const OTHER_NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.forge.other");

/// Pins the clock of the store's lock-taking work to [`TxnClock`] (#852): each call fails to
/// compile if its function goes back to `&Clock` or `&self`, where `now_unlocked` compiles.
#[expect(dead_code, reason = "a compile-time pin; it never runs")]
fn lock_taking_work_reads_a_txn_clock<'a>(
    txn: &'a DatabaseTransaction,
    clock: &'a TxnClock,
    namespace: &'a ReverseDns,
    instance: &'a RuntimeId,
    change: &'a TaskChange<'a>,
    request: &'a LaneClaim<'a>,
) -> impl Sized + 'a {
    (
        TaskStore::apply_row(txn, clock, namespace, 0, change),
        TaskStore::fence_row(txn, clock, namespace, 0, ProcessingToken::new(0)),
        TaskStore::claim_in(txn, clock, instance, request),
    )
}

/// The backends a scenario runs on.
#[derive(Clone, Copy, Debug)]
enum Backend {
    Sqlite,
    #[cfg(feature = "database-container-tests")]
    Postgres,
    #[cfg(feature = "database-container-tests")]
    MySql,
}

#[cfg(feature = "database-container-tests")]
fn suite() -> &'static aster_forge_test::suite::TestContainerSuite {
    static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
        std::sync::OnceLock::new();
    SUITE.get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("aster-forge-tasks"))
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// `1_780_000_000 + secs` seconds, UTC.
fn at(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_780_000_000 + secs, 0)
        .single()
        .expect("timestamp")
}

/// A page size, for listings.
fn page(limit: u64) -> aster_forge_api::PageLimit {
    aster_forge_api::PageLimit::new(limit, u64::MAX)
}

impl TaskStore {
    /// Cancels the queued task `id` and finishes the cancellation, as the consumer that claims it
    /// does (without the claim: the queued task's token is the one the request leaves).
    async fn cancel(
        &self,
        namespace: &ReverseDns,
        id: i64,
    ) -> Result<super::apply::Applied, super::TaskStoreError> {
        use super::apply::{Applied, TaskChange};
        let requested = self
            .apply(namespace, id, &TaskChange::RequestCancel)
            .await?;
        let Applied::Written { task, .. } = requested else {
            return Ok(requested);
        };
        self.apply(
            namespace,
            id,
            &TaskChange::AcknowledgeCancel {
                token: task.state.token,
            },
        )
        .await
    }
}

/// The tasks of a claim, as written.
trait IntoTasks {
    fn into_tasks(self) -> Vec<StoredTask>;
}

impl IntoTasks for Vec<super::claim::Claimed> {
    fn into_tasks(self) -> Vec<StoredTask> {
        self.into_iter().map(|claimed| claimed.task).collect()
    }
}

/// The filter naming every task (a purge's: every finished one).
const EVERY_TASK: &query::TaskListFilter<'static> = &query::TaskListFilter {
    kind: crate::queue::handle::TaskKindFilter::Any,
    subject: None,
    statuses: &[],
};

/// A listing's decoded and undecodable tasks, each newest first.
trait ListingParts {
    fn tasks(&self) -> Vec<StoredTask>;
    fn undecodable(&self) -> Vec<UndecodableTask>;
}

impl ListingParts for TaskListing {
    fn tasks(&self) -> Vec<StoredTask> {
        self.entries
            .iter()
            .filter_map(|entry| entry.clone().ok())
            .collect()
    }

    fn undecodable(&self) -> Vec<UndecodableTask> {
        self.entries
            .iter()
            .filter_map(|entry| entry.as_ref().err().copied())
            .collect()
    }
}

/// The runtime instance the tests claim as.
fn instance() -> RuntimeId {
    RuntimeId::parse("runtime-0123456789abcdef0123456789abcdef").expect("runtime id")
}

/// A migrated database, its pool, and a store reading a [`ManualClock`].
struct Tasks {
    database: TestDatabase,
    db: DatabaseConnection,
    store: TaskStore,
    clock: ManualClock,
}

impl Tasks {
    async fn open(backend: Backend) -> Self {
        let database = match backend {
            Backend::Sqlite => TestDatabase::sqlite("task-store"),
            #[cfg(feature = "database-container-tests")]
            Backend::Postgres => TestDatabase::postgres(suite(), "task_store").await,
            #[cfg(feature = "database-container-tests")]
            Backend::MySql => TestDatabase::mysql(suite(), "task_store").await,
        };
        let db = database.connect().await;
        let (store, clock) = connect(&db).await;
        Self {
            database,
            db,
            store,
            clock,
        }
    }

    /// The store, its clock set to `at`.
    fn at(&self, at: DateTime<Utc>) -> &TaskStore {
        self.clock.set(at);
        &self.store
    }

    /// How many quarantined tasks of `namespace` this store last reported.
    fn quarantined_count(&self, namespace: &ReverseDns) -> u64 {
        self.store
            .reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(namespace)
            .map_or(0, |report| report.quarantined)
    }

    /// Inserts `count` copies of `row` (new ids, the same values) in batches, returning their ids
    /// in order: for tests that need many rows ahead of a healthy one.
    async fn insert_copies(&self, row: &Model, count: usize) -> Vec<i64> {
        use super::entity::task::{ActiveModel, Column};
        use sea_orm::{
            ActiveValue, ColumnTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
        };

        let before = row.id;
        let mut written = 0;
        while written < count {
            let batch = (count - written).min(500);
            let rows = (0..batch).map(|_| {
                let mut copy: ActiveModel = row.clone().into();
                copy.id = ActiveValue::NotSet;
                copy
            });
            Entity::insert_many(rows)
                .exec(&self.db)
                .await
                .expect("copies");
            written += batch;
        }
        Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::Id.gt(before))
            .order_by_asc(Column::Id)
            .into_tuple()
            .all(&self.db)
            .await
            .expect("copy ids")
    }

    /// Whether the task `id` is quarantined, read without decoding the row.
    async fn quarantined(&self, id: i64) -> bool {
        use super::entity::task::Column;
        use sea_orm::{ColumnTrait as _, PaginatorTrait as _, QueryFilter as _};

        Entity::find()
            .filter(Column::Id.eq(id))
            .filter(Column::QuarantinedAt.is_not_null())
            .count(&self.db)
            .await
            .expect("count")
            == 1
    }

    /// The stored row of task `id`.
    async fn row(&self, id: i64) -> Model {
        Entity::find_by_id(id)
            .one(&self.db)
            .await
            .expect("read the task")
            .expect("the task exists")
    }

    /// Queues `task` at `at` in a transaction of its own.
    async fn enqueue(&self, at: DateTime<Utc>, task: NewTaskRow<'_>) -> StoredTask {
        let store = self.at(at);
        let outcome = aster_forge_db::transaction::with_transaction(&self.db, async |txn| {
            store.enqueue_in(txn, &NAMESPACE, task).await
        })
        .await
        .expect("enqueue");
        match outcome {
            TaskEnqueueOutcome::Inserted(task) => task,
            TaskEnqueueOutcome::Deduplicated(task) => panic!("deduplicated: {task:?}"),
        }
    }

    async fn close(self) {
        self.db.close().await.expect("close");
        self.database.cleanup().await;
    }
}

/// The domain's migrations on `db`, and a store connected from them with a test clock.
async fn connect(db: &DatabaseConnection) -> (TaskStore, ManualClock) {
    let clock = ManualClock::new(at(0));
    let ready = run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-tasks-store-test"),
        aster_forge_db::clock::Clock::new(Arc::new(clock.clone())),
    )
    .await
    .expect("the tasks migrations run");
    let store = TaskStore::connect(&ready, instance()).expect("the store connects");
    (store, clock)
}

/// A task of `kind` with no keys.
fn task(kind: &str) -> NewTaskRow<'_> {
    NewTaskRow {
        kind,
        display_name: "Render",
        payload_json: r#"{"n":1}"#.to_owned(),
        steps_json: None,
        dedupe_key: None,
        target: None,
        subject: None,
    }
}

async fn contract(backend: Backend) {
    enqueue::contract(backend).await;
    executor::contract(backend).await;
    finish::contract(backend).await;
    claims::contract(backend).await;
    purge::contract(backend).await;
    reads::contract(backend).await;
    run_columns::contract(backend).await;
    import::contract(backend).await;
    walk::contract(backend).await;
    quarantine::contract(backend).await;
    queue_handle::contract(backend).await;
    queue_api::contract(backend).await;
    consumers::contract(backend).await;
    upkeep::contract(backend).await;
}

/// One namespace's quarantined count never makes another's log (on its own, so a mutant of the
/// per-namespace state fails here first).
#[tokio::test]
async fn sqlite_namespaces_report_on_their_own() {
    purge::each_namespace_keeps_its_own_count(Backend::Sqlite).await;
}

#[tokio::test]
async fn sqlite_task_store() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_task_store() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_task_store() {
    contract(Backend::MySql).await;
}

/// The store needs a `max_allowed_packet` of 16 MiB on `MySQL` (one write carries up to three
/// JSON values of 4 MiB): a server with 8 MiB refuses to connect it, naming both sizes. A
/// container of its own, so the global setting reaches no other test.
#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_refuses_a_packet_below_16_mib() {
    use aster_forge_db::ExecuteSql as _;
    use aster_forge_db::schema::PacketTooSmall;

    let suite = aster_forge_test::suite::TestContainerSuite::new("aster-forge-tasks-packet");
    let database = TestDatabase::mysql(&suite, "task_packet").await;
    let setup = database.connect().await;
    setup
        .execute_sql("SET GLOBAL max_allowed_packet = 8388608")
        .await
        .expect("a smaller packet");
    setup.close().await.expect("close");
    // A new pool reads the new global setting.
    let db = database.connect().await;
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-tasks-packet-test"),
        aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(at(0)))),
    )
    .await
    .expect("the tasks migrations run");
    let error = TaskStore::connect(&ready, instance()).expect_err("too small a packet");
    assert_eq!(
        error.packet_too_small(),
        Some(PacketTooSmall {
            max_allowed_packet: 8_388_608,
            minimum: 16 * 1024 * 1024,
        })
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
