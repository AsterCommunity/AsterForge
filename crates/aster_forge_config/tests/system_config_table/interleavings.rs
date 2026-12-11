//! Every write that depends on the stored row decides on the locked row (`PostgreSQL`, `MySQL`;
//! `SQLite` serializes writers at `BEGIN IMMEDIATE`, see [`interleavings`]):
//! an operation paused right after its lock (a pause point) holds back a concurrent write, which
//! the server shows waiting. Before the fix each operation read without a lock, the concurrent
//! write committed first, and the operation then decided on its older read.

use std::future::Future;

use aster_forge_config::system::{
    ConfigSensitivity, ConfigSource, SeedReport, SystemConfigStore, SystemConfigStoreConfig,
    SystemConfigUpsert, ValueRewrite,
};
use aster_forge_db::schema::{ForgeStore, SchemaPreflight};
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::transaction::with_transaction;

use super::common::{Backend, second_connection};
use super::{COORDINATION_TIMEOUT, LOCKED_KEY, SEED_CONFIG, migrated, seed_value, upsert};
use sea_orm::DatabaseConnection;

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

aster_forge_config::define_config_registry! {
    static PROMOTING: ConfigRegistry<Promoting> = [PromotingSettings];
}
aster_forge_config::define_config_group! {
    group PromotingSettings: ConfigGroup<Promoting>;
    const LIMIT: String = (LOCKED_KEY, || "4".to_owned());
}

/// A store whose registry declares [`LOCKED_KEY`], so its seeding promotes a custom row of that
/// key to a system row.
fn promoting_config() -> SystemConfigStoreConfig {
    SystemConfigStoreConfig::new(&PROMOTING, &[])
}

/// Runs the future `operation` makes in a scenario task and pauses it at `point`, after it locked
/// [`LOCKED_KEY`]; then runs `concurrent` on `contender`, a connection of its own. The concurrent
/// write must wait for the paused operation (the server shows `contender`'s session waiting):
/// before the fix it read without a lock, so `concurrent` committed first and the operation then
/// decided on its older read. Returns the operation's and the concurrent write's results, both
/// finished.
async fn interleave<A, AF, B, BF>(
    db: &DatabaseConnection,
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
    use aster_forge_db::testing::interleave::Scenario;
    let session = Session::of(contender)
        .await
        .expect("session")
        .expect("a server session to observe");
    let scenario = Scenario::new();
    let after_lock = scenario.arm(point).expect("arm");
    let task = scenario.spawn("operation", operation());
    let paused = after_lock.reached().await.expect("the operation locked");
    let mut concurrent = tokio::spawn(concurrent());
    wait_for_lock_waiter(
        db,
        &[session],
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

/// An upsert that clears sensitivity (`NotSensitive`) decides on the locked row: a concurrent
/// upsert marking the key sensitive waits, and then writes its own value over the row, which
/// stays sensitive. Before the fix the concurrent upsert committed first and the first upsert,
/// on its older read, passed the add-only check and overwrote the value.
async fn an_upsert_decides_on_the_locked_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    store
        .upsert(upsert(&seed_value(LOCKED_KEY, "plain")))
        .await
        .expect("row");
    let second = second_connection(&database).await;
    let (first, other) = (store.clone(), store.clone());
    let operation_db = db.clone();
    let (cleared, sensitive) = interleave(
        &db,
        &second.clone(),
        "system_config_upsert.after_lock",
        move || async move {
            with_transaction(&operation_db, async |txn| {
                first
                    .upsert_in(
                        txn,
                        SystemConfigUpsert {
                            sensitivity: Some(ConfigSensitivity::NotSensitive),
                            ..upsert(&seed_value(LOCKED_KEY, "cleared"))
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
                            ..upsert(&seed_value(LOCKED_KEY, "secret"))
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
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A delete of a custom row decides on the locked row: seeding that promotes the key to a
/// system row waits, and then seeds the system default. Before the fix the seeding committed
/// first and the delete removed the now-system row by id.
async fn a_delete_decides_on_the_locked_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    store
        .upsert(upsert(&seed_value(LOCKED_KEY, "custom")))
        .await
        .expect("row");
    let seeding_db = second_connection(&database).await;
    let seeding = SystemConfigStore::connect(
        &SchemaPreflight::new(
            &seeding_db,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .require::<SystemConfigStore>()
        .run()
        .await
        .expect("preflight"),
        promoting_config(),
    )
    .expect("store");
    let custom_store = store.clone();
    let operation_db = db.clone();
    let (deleted, seeded) = interleave(
        &db,
        &seeding_db,
        "system_config_delete.after_lock",
        move || async move {
            with_transaction(&operation_db, async |txn| {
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
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A rewrite decides on the locked row: an upsert of a new value waits, then writes it. Before
/// the fix the upsert committed first and the rewrite wrote the rewritten older value over it,
/// keeping the upsert's `updated_at` and `updated_by`.
async fn a_rewrite_decides_on_the_locked_row(backend: Backend) {
    // A rewrite repairs a registered setting: the seed registry's `site_name`.
    const KEY: &str = "site_name";
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    store
        .upsert(upsert(&seed_value(KEY, "old")))
        .await
        .expect("row");
    let second = second_connection(&database).await;
    let (rewriter, writer) = (store.clone(), store.clone());
    let operation_db = db.clone();
    let (rewritten, written) = interleave(
        &db,
        &second.clone(),
        "system_config_rewrite.after_lock",
        move || async move {
            with_transaction(&operation_db, async |txn| {
                rewriter
                    .rewrite_value_in(txn, KEY, |value| Some(value.to_uppercase()))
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
                            ..upsert(&seed_value(KEY, "new"))
                        },
                    )
                    .await
            })
            .await
        },
    )
    .await;
    assert_eq!(rewritten.expect("the rewrite ran"), ValueRewrite::Rewritten);
    written.expect("the upsert follows");
    let row = store.find(KEY).await.expect("find").expect("row");
    assert_eq!((row.value.as_str(), row.updated_by), ("new", Some(7)));
    db.close().await.expect("close");
    database.cleanup().await;
}
