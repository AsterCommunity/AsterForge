//! Store tests on `SQLite`, over the table the domain's migrations create. The startup contract,
//! the facade and the pause-point interleavings run on every backend in
//! `tests/runtime_lease_table.rs`; the driver-dependent races there (row locks, lock waits) run on
//! `PostgreSQL` and `MySQL` only, with `database-container-tests`.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseBackend, EntityTrait};
use std::error::Error as _;

use aster_forge_db::schema::ForgeStore;
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

use super::{
    Entity, FencedWrite, RuntimeLeaseDbStore, RuntimeLeaseFenceError, RuntimeLeaseStoreError,
};
use crate::{RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseFence, RuntimeLeaseOwner};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::time::ManualClock;

const LEASE: &str = "aster.test";
// A `static`: claims borrow it beyond the function that builds them.
static LEASE_ID: aster_forge_utils::reverse_dns::ReverseDns =
    aster_forge_utils::reverse_dns::ReverseDns::new(LEASE);

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// A store and the clock set on the `ForgeReady` it was connected from. Every lease write reads
/// the clock, so a test sets it to the time the write happens at; clones share the store's pool
/// and the clock.
#[derive(Clone)]
struct Leases {
    store: RuntimeLeaseDbStore,
    clock: ManualClock,
}

impl Leases {
    async fn try_acquire(
        &self,
        owner_id: &RuntimeId,
        at: DateTime<Utc>,
        ttl_secs: u64,
    ) -> Result<RuntimeLeaseAcquire, RuntimeLeaseStoreError> {
        self.clock.set(at);
        self.store.try_acquire(claim(owner_id, ttl_secs)).await
    }

    /// Renews `fence` at `at` to expire at `expires_at`.
    async fn renew(
        &self,
        fence: &RuntimeLeaseFence,
        at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<FencedWrite, RuntimeLeaseStoreError> {
        self.clock.set(at);
        let ttl = (expires_at - at).to_std().expect("a positive TTL");
        self.store.renew(fence, ttl).await
    }

    async fn release(
        &self,
        fence: &RuntimeLeaseFence,
        at: DateTime<Utc>,
    ) -> Result<(), RuntimeLeaseStoreError> {
        self.clock.set(at);
        self.store.release(fence).await
    }
}

/// The wall-clock time the tests start at.
fn start() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time")
}

/// One in-memory `SQLite` database (a single connection, so every handle sees it) migrated by
/// this domain's entries, plus a table for guarded writes, and the store connected from it with a
/// [`ManualClock`].
async fn sqlite_store() -> Leases {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options)
        .await
        .expect("sqlite memory database should connect");
    let clock = ManualClock::new(start());
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-runtime-store-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(clock.clone())),
    )
    .await
    .expect("the runtime migrations run");
    db.execute_sql("CREATE TABLE guarded_writes (id INTEGER PRIMARY KEY)")
        .await
        .expect("guarded write table should be created");
    let store = RuntimeLeaseDbStore::connect(&ready, ()).expect("the store connects");
    Leases { store, clock }
}

/// The runtime id of test owner `name`: `runtime-`, the hex of `name`'s bytes, zero-padded to 32
/// digits (names up to 16 bytes), so distinct names are distinct ids.
fn owner(name: &str) -> RuntimeId {
    let hex: String = name
        .bytes()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect();
    assert!(hex.len() <= 32, "test owner name too long: {name}");
    RuntimeId::parse(&format!("runtime-{hex:0<32}")).expect("a valid runtime id")
}

fn claim(owner_id: &RuntimeId, ttl_secs: u64) -> RuntimeLeaseClaim<'_> {
    RuntimeLeaseClaim {
        lease_id: &LEASE_ID,
        owner_id,
        ttl: Duration::from_secs(ttl_secs),
    }
}

fn fence(owner_id: &str, generation: i64) -> RuntimeLeaseFence {
    RuntimeLeaseFence {
        lease_id: LEASE_ID.clone(),
        owner_id: owner(owner_id),
        generation,
    }
}

/// The `Acquired` result of `owner_id` on [`LEASE_ID`]: acquired at `at` (already the store's
/// microsecond reading) with `ttl_secs`.
fn acquired_by(
    owner_id: &str,
    generation: i64,
    at: DateTime<Utc>,
    ttl_secs: u64,
) -> RuntimeLeaseAcquire {
    RuntimeLeaseAcquire::Acquired {
        owner: RuntimeLeaseOwner {
            lease_id: LEASE_ID.clone(),
            owner_id: owner(owner_id),
            generation,
            expires_at: at
                + chrono::Duration::from_std(std::time::Duration::from_secs(ttl_secs))
                    .expect("a small TTL"),
        },
    }
}

async fn acquire(
    store: &Leases,
    owner_id: &str,
    now: DateTime<Utc>,
    ttl_secs: u64,
) -> RuntimeLeaseAcquire {
    store
        .try_acquire(&owner(owner_id), now, ttl_secs)
        .await
        .expect("acquire should query")
}

async fn stored_generation(store: &Leases) -> i64 {
    Entity::find_by_id(LEASE.to_string())
        .one(&store.store.db)
        .await
        .expect("lease row should load")
        .expect("lease row should exist")
        .generation
}

/// Runs one guarded write: fence check, then an insert, in one transaction.
async fn guarded_write(
    store: &Leases,
    fence: &RuntimeLeaseFence,
    id: i64,
) -> Result<(), RuntimeLeaseFenceError> {
    with_transaction(&store.store.db, async |txn| {
        let _fenced = store.store.check_fence_in(txn, fence).await?;
        txn.execute_sql(&format!("INSERT INTO guarded_writes (id) VALUES ({id})"))
            .await
            .map_err(aster_forge_db::DbError::from)?;
        Ok::<_, RuntimeLeaseFenceError>(())
    })
    .await
}

async fn guarded_rows(store: &Leases) -> Vec<i64> {
    store
        .store
        .db
        .query_all_raw(sea_orm::Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT id FROM guarded_writes ORDER BY id",
        ))
        .await
        .expect("guarded rows should load")
        .iter()
        .map(|row| row.try_get_by_index::<i64>(0).expect("id column"))
        .collect()
}

#[tokio::test]
async fn acquiring_new_lease_inserts_owner_at_generation_one() {
    let store = sqlite_store().await;
    assert_eq!(
        acquire(&store, "node-a", start(), 30).await,
        acquired_by("node-a", 1, start(), 30)
    );
    assert_eq!(stored_generation(&store).await, 1);
}

#[tokio::test]
async fn held_unexpired_lease_returns_standby_owner_without_moving_the_generation() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 30).await;

    match acquire(&store, "node-b", now, 30).await {
        RuntimeLeaseAcquire::Standby { owner: Some(owner) } => {
            assert_eq!(owner.owner_id, self::owner("node-a"));
            assert_eq!(
                owner,
                RuntimeLeaseOwner {
                    lease_id: LEASE_ID.clone(),
                    owner_id: self::owner("node-a"),
                    generation: 1,
                    expires_at: now + chrono::Duration::seconds(30),
                }
            );
            assert_eq!(owner.fence(), fence("node-a", 1));
        }
        other => panic!("expected standby owner, got {other:?}"),
    }
    assert_eq!(stored_generation(&store).await, 1);
}

/// A row whose stored `owner_id` is not a runtime id (only a lease copied from the legacy
/// `runtime_leases` table can carry one): an acquisition still sees the lease as held and stands
/// by without owner details, `current_holder` names the unreadable owner instead of pretending
/// the lease is free, and the next takeover stores a typed owner (#988).
#[tokio::test]
async fn a_stored_owner_that_is_not_a_runtime_id_is_reported_not_hidden() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 30).await;
    store
        .store
        .db
        .execute_sql("UPDATE aster_forge_runtime_leases SET owner_id = 'legacy-owner'")
        .await
        .expect("rewrite the owner as legacy text");

    store.clock.set(now);
    let error = store
        .store
        .current_holder(&LEASE_ID)
        .await
        .expect_err("a text owner is not a runtime id");
    assert!(matches!(
        error,
        RuntimeLeaseStoreError::StoredOwnerNotRuntimeId(_)
    ));
    assert!(
        error.source().is_some(),
        "the parse error stays as the source"
    );

    assert_eq!(
        acquire(&store, "node-b", now, 30).await,
        RuntimeLeaseAcquire::Standby { owner: None },
        "the lease is still held; only its owner details are unavailable"
    );

    let expiry = now + chrono::Duration::seconds(30);
    assert_eq!(
        acquire(&store, "node-b", expiry, 30).await,
        acquired_by("node-b", 2, expiry, 30)
    );
    store.clock.set(expiry);
    assert_eq!(
        store.store.current_holder(&LEASE_ID).await.expect("holder"),
        Some(RuntimeLeaseOwner {
            lease_id: LEASE_ID.clone(),
            owner_id: self::owner("node-b"),
            generation: 2,
            expires_at: expiry + chrono::Duration::seconds(30),
        })
    );
}

#[tokio::test]
async fn expiry_is_the_exact_takeover_boundary() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 10).await;
    let expiry = now + chrono::Duration::seconds(10);

    assert!(matches!(
        acquire(
            &store,
            "node-b",
            expiry - chrono::Duration::microseconds(1),
            30
        )
        .await,
        RuntimeLeaseAcquire::Standby { .. }
    ));
    assert_eq!(
        acquire(&store, "node-b", expiry, 30).await,
        acquired_by("node-b", 2, expiry, 30)
    );
}

#[tokio::test]
async fn every_takeover_increments_the_generation_and_renewal_never_does() {
    let store = sqlite_store().await;
    let now = start();
    assert_eq!(
        acquire(&store, "node-a", now, 1).await,
        acquired_by("node-a", 1, now, 1)
    );
    for second in 0..3 {
        let at = now + chrono::Duration::milliseconds(200 * (second + 1));
        assert_eq!(
            store
                .renew(&fence("node-a", 1), at, at + chrono::Duration::seconds(1))
                .await
                .expect("renew should query"),
            FencedWrite::Applied
        );
        assert_eq!(stored_generation(&store).await, 1);
    }

    let later = now + chrono::Duration::seconds(5);
    assert_eq!(
        acquire(&store, "node-b", later, 1).await,
        acquired_by("node-b", 2, later, 1)
    );
    let later = later + chrono::Duration::seconds(5);
    assert_eq!(
        acquire(&store, "node-a", later, 1).await,
        acquired_by("node-a", 3, later, 1)
    );
    // The same owner reacquiring its own live row is a new acquisition too.
    assert_eq!(
        acquire(&store, "node-a", later, 30).await,
        acquired_by("node-a", 4, later, 30)
    );
}

/// Two reacquisitions by the holder both read generation 1 before either writes (pinned at
/// `runtime_lease_acquire.after_read`) and are released together. `owner_or_expired` holds for
/// both, so only the generation compare-and-set separates them: exactly one lands on generation
/// 2, the other stands by with generation 2 as the holder's, and generation 2 is stored. The
/// scripted orders, also against renewal and release, run on every backend in
/// `tests/runtime_lease_table/interleavings.rs`.
#[tokio::test]
async fn reacquisitions_by_the_same_owner_reading_one_generation_have_exactly_one_winner() {
    use aster_forge_db::testing::interleave::Scenario;

    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 30).await;
    let scenario = Scenario::new();
    let after_read = scenario
        .arm("runtime_lease_acquire.after_read")
        .expect("arm");
    let mut tasks = Vec::new();
    let mut paused = Vec::new();
    for label in ["first", "second"] {
        let claimant = store.clone();
        tasks.push(scenario.spawn(label, async move {
            claimant.try_acquire(&owner("node-a"), now, 30).await
        }));
        paused.push(after_read.reached().await.expect("read generation 1"));
    }
    for hit in paused {
        hit.release();
    }
    let mut outcomes = Vec::new();
    for task in tasks {
        outcomes.push(task.join().await.expect("claimant task").expect("acquire"));
    }
    outcomes.sort_by_key(|outcome| matches!(outcome, RuntimeLeaseAcquire::Standby { .. }));
    assert_eq!(
        outcomes,
        [
            acquired_by("node-a", 2, now, 30),
            RuntimeLeaseAcquire::Standby {
                owner: Some(RuntimeLeaseOwner {
                    lease_id: LEASE_ID.clone(),
                    owner_id: owner("node-a"),
                    generation: 2,
                    expires_at: now + chrono::Duration::seconds(30),
                }),
            },
        ]
    );
    assert_eq!(stored_generation(&store).await, 2);
}

#[tokio::test]
async fn an_exhausted_generation_is_refused_instead_of_reissued() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now - chrono::Duration::seconds(60), 1).await;
    store
        .store
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_runtime_leases SET generation = {}",
            i64::MAX
        ))
        .await
        .expect("exhaust");
    for name in ["node-a", "node-b"] {
        let error = store
            .try_acquire(&owner(name), now, 30)
            .await
            .expect_err("no generation left");
        assert!(matches!(error, RuntimeLeaseStoreError::GenerationExhausted));
    }
    assert_eq!(stored_generation(&store).await, i64::MAX);
    let row = Entity::find_by_id(LEASE.to_string())
        .one(&store.store.db)
        .await
        .expect("row")
        .expect("row exists");
    assert_eq!(
        row.owner_id,
        owner("node-a").as_str(),
        "the row is left untouched"
    );
}

#[tokio::test]
async fn a_claimant_whose_clock_lags_the_expiry_stays_standby() {
    // Wall-clock skew: B's clock reads 1s before A's expiry although A has
    // stalled. B must not take over until its own clock passes the expiry;
    // the leader's local deadline (TTL - margin) covers that skew.
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 10).await;
    let lagging = now + chrono::Duration::seconds(9);
    assert!(matches!(
        acquire(&store, "node-b", lagging, 30).await,
        RuntimeLeaseAcquire::Standby { .. }
    ));
    assert_eq!(stored_generation(&store).await, 1);
}

#[tokio::test]
async fn renew_requires_matching_owner_and_generation() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 30).await;
    let later = now + chrono::Duration::seconds(1);
    let expires = now + chrono::Duration::seconds(31);

    for stale in [fence("node-b", 1), fence("node-a", 0), fence("node-a", 2)] {
        assert_eq!(
            store.renew(&stale, later, expires).await.expect("renew"),
            FencedWrite::Fenced
        );
    }
    assert_eq!(
        store
            .renew(&fence("node-a", 1), later, expires)
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
}

#[tokio::test]
async fn release_requires_matching_fence_and_keeps_the_generation() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 30).await;
    for stale in [fence("node-b", 1), fence("node-a", 2)] {
        store.release(&stale, now).await.expect("release");
    }
    assert!(matches!(
        acquire(&store, "node-c", now, 30).await,
        RuntimeLeaseAcquire::Standby { .. }
    ));

    store
        .release(&fence("node-a", 1), now)
        .await
        .expect("release");
    assert_eq!(stored_generation(&store).await, 1, "release never resets");
    assert_eq!(
        acquire(&store, "node-c", now, 30).await,
        acquired_by("node-c", 2, now, 30),
        "a released lease is immediately acquirable at the next generation"
    );
}

#[tokio::test]
async fn a_renewal_arriving_after_release_cannot_revive_the_lease() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 30).await;
    let leader_a = fence("node-a", 1);
    // The renewal was sent before the release but reaches the database after it.
    let sent = now + chrono::Duration::seconds(1);
    store
        .release(&leader_a, now + chrono::Duration::seconds(2))
        .await
        .expect("release");
    assert_eq!(
        store
            .renew(&leader_a, sent, sent + chrono::Duration::seconds(30))
            .await
            .expect("renew"),
        FencedWrite::Fenced,
        "a released lease is not renewable"
    );
    // A claimant whose clock is behind the releaser's still takes over at once.
    assert_eq!(
        acquire(&store, "node-b", now - chrono::Duration::seconds(10), 30).await,
        acquired_by("node-b", 2, now - chrono::Duration::seconds(10), 30)
    );
}

#[tokio::test]
async fn a_naturally_expired_untaken_lease_can_still_be_renewed() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now - chrono::Duration::seconds(60), 1).await;
    assert_eq!(
        store
            .renew(
                &fence("node-a", 1),
                now,
                now + chrono::Duration::seconds(30)
            )
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    assert!(matches!(
        acquire(&store, "node-b", now, 30).await,
        RuntimeLeaseAcquire::Standby { .. }
    ));
    assert_eq!(stored_generation(&store).await, 1);
}

#[tokio::test]
async fn stale_leader_write_is_rejected_after_another_instance_takes_over() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 1).await;
    let leader_a = fence("node-a", 1);
    guarded_write(&store, &leader_a, 1)
        .await
        .expect("the current leader may write");

    // A stalls past expiry; B takes over while A still believes it leads.
    acquire(&store, "node-b", now + chrono::Duration::seconds(2), 30).await;
    let error = guarded_write(&store, &leader_a, 2)
        .await
        .expect_err("a superseded fence must be rejected");
    assert!(error.is_superseded());
    assert!(matches!(
        error,
        RuntimeLeaseFenceError::Superseded {
            held: 1,
            current: Some(2)
        }
    ));

    guarded_write(&store, &fence("node-b", 2), 3)
        .await
        .expect("the new leader is not falsely rejected");
    assert_eq!(
        guarded_rows(&store).await,
        vec![1, 3],
        "write 2 rolled back"
    );
}

#[tokio::test]
async fn clean_handoff_has_no_false_rejections() {
    let store = sqlite_store().await;
    let now = start();
    acquire(&store, "node-a", now, 30).await;
    let leader_a = fence("node-a", 1);
    for (id, at) in [(1, 1), (2, 2)] {
        let at = now + chrono::Duration::seconds(at);
        assert_eq!(
            store
                .renew(&leader_a, at, at + chrono::Duration::seconds(30))
                .await
                .expect("renew"),
            FencedWrite::Applied
        );
        guarded_write(&store, &leader_a, id)
            .await
            .expect("renewals keep the fence valid");
    }
    store.release(&leader_a, now).await.expect("release");
    acquire(&store, "node-b", now + chrono::Duration::seconds(3), 30).await;
    guarded_write(&store, &fence("node-b", 2), 3)
        .await
        .expect("new leader writes right after a clean handoff");
    assert!(
        guarded_write(&store, &leader_a, 4)
            .await
            .expect_err("the released fence is stale")
            .is_superseded()
    );
    assert_eq!(guarded_rows(&store).await, vec![1, 2, 3]);
}

#[tokio::test]
async fn fence_check_on_a_missing_or_expired_but_untaken_lease() {
    let store = sqlite_store().await;
    let missing = guarded_write(&store, &fence("node-a", 1), 1)
        .await
        .expect_err("no lease row means no leadership");
    assert!(matches!(
        missing,
        RuntimeLeaseFenceError::Superseded {
            held: 1,
            current: None
        }
    ));

    // Expired but nobody took over: the generation still matches, so the
    // write is safe and allowed (expiry is not part of the fence).
    acquire(&store, "node-a", start() - chrono::Duration::seconds(60), 1).await;
    guarded_write(&store, &fence("node-a", 1), 2)
        .await
        .expect("an untaken expired lease still fences correctly");
}

/// The fence is owner and generation together: another owner's fence carrying the current
/// generation does not pass, and neither does the holder's own id with another generation.
#[tokio::test]
async fn fence_check_requires_the_owner_and_the_generation() {
    let store = sqlite_store().await;
    acquire(&store, "node-a", start(), 30).await;
    for (stale, current) in [(fence("node-b", 1), 1), (fence("node-a", 2), 1)] {
        let error = guarded_write(&store, &stale, 1)
            .await
            .expect_err("a fence that does not match the stored row");
        assert!(
            matches!(
                error,
                RuntimeLeaseFenceError::Superseded { held, current: Some(stored) }
                    if held == stale.generation && stored == current
            ),
            "{stale:?}: {error:?}"
        );
    }
    guarded_write(&store, &fence("node-a", 1), 2)
        .await
        .expect("the holder's fence passes");
    assert_eq!(guarded_rows(&store).await, vec![2]);
}

/// Every write is dated by the store's own clock: an acquisition and a renewal store
/// `runtime_lease_expires_at` of the reading, a release keeps its epoch marker and dates
/// `updated_at` with it, and a reading no backend stores is refused before anything is written.
#[tokio::test]
async fn writes_are_dated_by_the_store_clock_and_refuse_an_unstorable_reading() {
    use aster_forge_utils::time::TimestampProblem;

    let store = sqlite_store().await;
    let row = async || {
        Entity::find_by_id(LEASE.to_string())
            .one(&store.store.db)
            .await
            .expect("row")
    };
    let before_epoch = DateTime::UNIX_EPOCH - chrono::Duration::microseconds(1);
    store.clock.set(before_epoch);
    let refused = store
        .store
        .try_acquire(claim(&owner("node-a"), 30))
        .await
        .expect_err("a pre-epoch reading");
    assert!(matches!(
        refused,
        RuntimeLeaseStoreError::Clock(TimestampProblem::BeforeUnixEpoch)
    ));
    assert!(row().await.is_none(), "nothing was written");

    let at = start() + chrono::Duration::microseconds(7);
    acquire(&store, "node-a", at, 30).await;
    let acquired = row().await.expect("row exists");
    assert_eq!(acquired.created_at, at);
    assert_eq!(acquired.last_renewed_at, at);
    assert_eq!(acquired.expires_at, at + chrono::Duration::seconds(30));

    let renewed_at = at + chrono::Duration::seconds(5);
    store.clock.set(renewed_at);
    assert_eq!(
        store
            .store
            .renew(&fence("node-a", 1), Duration::from_secs(10))
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    let renewed = row().await.expect("row exists");
    assert_eq!(renewed.last_renewed_at, renewed_at);
    assert_eq!(
        renewed.expires_at,
        renewed_at + chrono::Duration::seconds(10)
    );

    store.clock.set(before_epoch);
    for refused in [
        store
            .store
            .renew(&fence("node-a", 1), Duration::from_secs(10))
            .await
            .map(|_| ()),
        store.store.release(&fence("node-a", 1)).await,
    ] {
        assert!(matches!(
            refused,
            Err(RuntimeLeaseStoreError::Clock(
                TimestampProblem::BeforeUnixEpoch
            ))
        ));
    }
    assert_eq!(
        row().await.expect("row exists"),
        renewed,
        "nothing was written"
    );

    let released_at = renewed_at + chrono::Duration::seconds(1);
    store.clock.set(released_at);
    store
        .store
        .release(&fence("node-a", 1))
        .await
        .expect("release");
    let released = row().await.expect("row exists");
    assert_eq!(released.updated_at, released_at);
    assert_eq!(released.expires_at, DateTime::UNIX_EPOCH);
}

/// Database failures keep Forge's classification as the source, and the display text names the
/// operation, not the driver message.
#[test]
fn database_errors_are_sources_not_display_text() {
    use std::error::Error as _;
    let store = RuntimeLeaseStoreError::from(aster_forge_db::DbError::from(
        sea_orm::DbErr::Custom("driver says no".to_owned()),
    ));
    assert_eq!(
        store.to_string(),
        "the runtime lease database operation failed"
    );
    assert!(matches!(store, RuntimeLeaseStoreError::Database(_)));
    // The driver text stays inside the `DriverError`: not in `Debug`, nor in any source (#261).
    assert!(store.source().is_some());
    let shown = rendered(&store);
    assert!(!shown.contains("driver says no"), "{shown}");
    assert!(
        RuntimeLeaseStoreError::GenerationExhausted
            .source()
            .is_none()
    );
    let fence = RuntimeLeaseFenceError::from(aster_forge_db::DbError::from(
        sea_orm::DbErr::Custom("driver says no".to_owned()),
    ));
    assert_eq!(
        fence.to_string(),
        "the runtime lease fence check could not read the lease row"
    );
    assert!(!fence.is_superseded());
    assert!(matches!(fence, RuntimeLeaseFenceError::Database(_)));
    assert!(fence.source().is_some());
    let shown = rendered(&fence);
    assert!(!shown.contains("driver says no"), "{shown}");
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

/// Two leases with the same owner at the same generation: renewing or releasing one writes only
/// that lease's row, since the write matches the lease id as well as the fence.
#[tokio::test]
async fn a_fenced_write_touches_only_its_own_lease() {
    static OTHER_ID: aster_forge_utils::reverse_dns::ReverseDns =
        aster_forge_utils::reverse_dns::ReverseDns::new("aster.other");
    let store = sqlite_store().await;
    let now = start();
    let node = owner("node-a");
    acquire(&store, "node-a", now, 30).await;
    store.clock.set(now);
    let other = store
        .store
        .try_acquire(RuntimeLeaseClaim {
            lease_id: &OTHER_ID,
            owner_id: &node,
            ttl: Duration::from_secs(30),
        })
        .await
        .expect("acquire the other lease");
    assert_eq!(
        other,
        RuntimeLeaseAcquire::Acquired {
            owner: RuntimeLeaseOwner {
                lease_id: OTHER_ID.clone(),
                owner_id: node.clone(),
                generation: 1,
                expires_at: now + chrono::Duration::seconds(30),
            },
        }
    );
    let other_row = || async {
        Entity::find_by_id("aster.other".to_string())
            .one(&store.store.db)
            .await
            .expect("load")
            .expect("the other lease")
    };
    let before = other_row().await;

    let later = now + chrono::Duration::seconds(1);
    assert_eq!(
        store
            .renew(
                &fence("node-a", 1),
                later,
                now + chrono::Duration::seconds(60)
            )
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    assert_eq!(
        other_row().await,
        before,
        "a renewal of one lease leaves the other"
    );
    store
        .release(&fence("node-a", 1), later)
        .await
        .expect("release");
    assert_eq!(
        other_row().await,
        before,
        "a release of one lease leaves the other"
    );
}
