//! Every write that depends on the stored row decides on the locked row (`PostgreSQL`, `MySQL`;
//! `SQLite` serializes writers at `BEGIN IMMEDIATE`, see [`interleavings`]):
//! an operation paused right after its lock (a pause point) holds back a concurrent write, which
//! the server shows waiting. Before the fix each operation read without a lock, the concurrent
//! write committed first, and the operation then decided on its older read.

use std::future::Future;

use aster_forge_config::{
    ConfigDefinition, ConfigRegistry, ConfigSensitivity, ConfigSource, SeedReport,
    SystemConfigStore, SystemConfigStoreConfig, SystemConfigUpsert,
};
use aster_forge_db::schema::{ForgeStore, SchemaPreflight};
use aster_forge_db::transaction::with_transaction;
use sea_orm::DatabaseBackend;

use super::common::{Backend, TestDatabase};
use super::{
    COORDINATION_TIMEOUT, LOCKED_KEY, SEED_CONFIG, expect_blocked, migrated, session_id, upsert,
};

/// Row-lock interleavings, run on `PostgreSQL` and `MySQL` only. `SQLite` has no row locks:
/// Forge's write transactions begin `IMMEDIATE`, so an operation holds the database writer lock
/// from its `BEGIN` and a concurrent writer cannot even begin until it commits; there is no
/// window between an operation's lock and its write for another writer to enter.
/// `a_second_holder_waits_and_reads_the_committed_value` checks that `SQLite` wait at `BEGIN`.
pub(super) async fn interleavings(backend: Backend) {
    an_upsert_decides_on_the_locked_row(backend).await;
    a_delete_decides_on_the_locked_row(backend).await;
    a_rewrite_decides_on_the_locked_row(backend).await;
}

/// A store whose registry declares [`LOCKED_KEY`], so its seeding promotes a custom row of that
/// key to a system row.
fn promoting_config() -> SystemConfigStoreConfig {
    fn limit_default() -> String {
        "4".to_owned()
    }
    static PROMOTING: ConfigRegistry = ConfigRegistry::new(&[ConfigDefinition {
        key: LOCKED_KEY,
        default_fn: limit_default,
        ..ConfigDefinition::private_system()
    }]);
    SystemConfigStoreConfig::new(&PROMOTING, &[])
}

/// Runs the future `operation` makes in a scenario task and pauses it at `point`, after it locked
/// [`LOCKED_KEY`]; then runs `concurrent` on `contender`, a connection of its own. The concurrent
/// write must wait for the paused operation (the server shows `contender`'s session waiting):
/// before the fix it read without a lock, so `concurrent` committed first and the operation then
/// decided on its older read. Returns the operation's and the concurrent write's results, both
/// finished.
async fn interleave<A, AF, B, BF>(
    database: &TestDatabase,
    contender: &sea_orm::DatabaseConnection,
    point: &'static str,
    operation: A,
    concurrent: B,
) -> (AF::Output, BF::Output)
where
    A: FnOnce() -> AF,
    AF: Future + Send + 'static,
    AF::Output: Send + 'static,
    B: FnOnce() -> BF,
    BF: Future + Send + 'static,
    BF::Output: Send + std::fmt::Debug + 'static,
{
    use aster_forge_db::interleave::Scenario;
    let backend = database_backend(database);
    let session = session_id(backend, contender)
        .await
        .expect("a server session to observe");
    let scenario = Scenario::new();
    let after_lock = scenario.arm(point).expect("arm");
    let task = scenario.spawn("operation", operation());
    let paused = after_lock.reached().await.expect("the operation locked");
    let mut concurrent = tokio::spawn(concurrent());
    expect_blocked(
        &database.db,
        backend,
        session,
        &mut concurrent,
        "the concurrent write did not wait for the locked row",
    )
    .await;
    paused.release();
    let operation = task.join().await.expect("the operation finished");
    let concurrent = tokio::time::timeout(COORDINATION_TIMEOUT, concurrent)
        .await
        .expect("the concurrent write should finish")
        .expect("concurrent task");
    (operation, concurrent)
}

fn database_backend(database: &TestDatabase) -> Backend {
    match database.backend() {
        #[cfg(feature = "database-container-tests")]
        DatabaseBackend::Postgres => Backend::Postgres,
        #[cfg(feature = "database-container-tests")]
        DatabaseBackend::MySql => Backend::MySql,
        _ => Backend::Sqlite,
    }
}

/// An upsert that clears sensitivity (`NotSensitive`) decides on the locked row: a concurrent
/// upsert marking the key sensitive waits, and then writes its own value over the row, which
/// stays sensitive. Before the fix the concurrent upsert committed first and the first upsert,
/// on its older read, passed the add-only check and overwrote the value.
async fn an_upsert_decides_on_the_locked_row(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    store
        .upsert(upsert(LOCKED_KEY, "plain"))
        .await
        .expect("row");
    let second = database.second_connection().await;
    let (first, other) = (store.clone(), store.clone());
    let db = database.db.clone();
    let (cleared, sensitive) = interleave(
        &database,
        &second.clone(),
        "system_config_upsert.after_lock",
        move || async move {
            with_transaction(&db, async |txn| {
                first
                    .upsert_in(
                        txn,
                        SystemConfigUpsert {
                            sensitivity: Some(ConfigSensitivity::NotSensitive),
                            ..upsert(LOCKED_KEY, "cleared")
                        },
                    )
                    .await
            })
            .await
        },
        move || async move {
            with_transaction(&second, async |txn| {
                other
                    .upsert_in(
                        txn,
                        SystemConfigUpsert {
                            sensitivity: Some(ConfigSensitivity::Sensitive),
                            ..upsert(LOCKED_KEY, "secret")
                        },
                    )
                    .await
            })
            .await
        },
    )
    .await;
    assert!(
        !cleared
            .expect("the first upsert saw a plain row")
            .is_sensitive
    );
    assert!(sensitive.expect("the second upsert follows").is_sensitive);
    let row = store.find(LOCKED_KEY).await.expect("find").expect("row");
    assert_eq!((row.value.as_str(), row.is_sensitive), ("secret", true));
    database.cleanup().await;
}

/// A delete of a custom row decides on the locked row: seeding that promotes the key to a
/// system row waits, and then seeds the system default. Before the fix the seeding committed
/// first and the delete removed the now-system row by id.
async fn a_delete_decides_on_the_locked_row(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    store
        .upsert(upsert(LOCKED_KEY, "custom"))
        .await
        .expect("row");
    let seeding_db = database.second_connection().await;
    let seeding = SystemConfigStore::connect_with(
        &SchemaPreflight::new(&seeding_db)
            .require::<SystemConfigStore>()
            .run()
            .await
            .expect("preflight"),
        promoting_config(),
    )
    .expect("store");
    let custom_store = store.clone();
    let db = database.db.clone();
    let (deleted, seeded) = interleave(
        &database,
        &seeding_db,
        "system_config_delete.after_lock",
        move || async move {
            with_transaction(&db, async |txn| {
                custom_store.delete_custom_in(txn, LOCKED_KEY).await
            })
            .await
        },
        move || async move { seeding.ensure_defaults().await },
    )
    .await;
    deleted.expect("the custom row is deleted");
    assert_eq!(
        seeded.expect("seeding follows"),
        SeedReport {
            inserted: 1,
            deprecated_deleted: 0,
        }
    );
    let row = store.find(LOCKED_KEY).await.expect("find").expect("row");
    assert_eq!(
        (row.source, row.value.as_str()),
        (ConfigSource::System, "4")
    );
    database.cleanup().await;
}

/// A rewrite decides on the locked row: an upsert of a new value waits, then writes it. Before
/// the fix the upsert committed first and the rewrite wrote the rewritten older value over it,
/// keeping the upsert's `updated_at` and `updated_by`.
async fn a_rewrite_decides_on_the_locked_row(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    store.upsert(upsert(LOCKED_KEY, "old")).await.expect("row");
    let second = database.second_connection().await;
    let (rewriter, writer) = (store.clone(), store.clone());
    let db = database.db.clone();
    let (rewritten, written) = interleave(
        &database,
        &second.clone(),
        "system_config_rewrite.after_lock",
        move || async move {
            with_transaction(&db, async |txn| {
                rewriter
                    .rewrite_value_in(txn, LOCKED_KEY, |value| Some(value.to_uppercase()))
                    .await
            })
            .await
        },
        move || async move {
            with_transaction(&second, async |txn| {
                writer
                    .upsert_in(
                        txn,
                        SystemConfigUpsert {
                            updated_by: Some(7),
                            ..upsert(LOCKED_KEY, "new")
                        },
                    )
                    .await
            })
            .await
        },
    )
    .await;
    assert!(rewritten.expect("the rewrite ran"));
    written.expect("the upsert follows");
    let row = store.find(LOCKED_KEY).await.expect("find").expect("row");
    assert_eq!((row.value.as_str(), row.updated_by), ("new", Some(7)));
    database.cleanup().await;
}
