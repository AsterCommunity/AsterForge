//! Store tests on `SQLite`, over the table the domain's migrations create, through the inherent
//! methods (the stored row is read through the crate-private entity). The startup contract and
//! the facade run on every backend in `tests/scheduled_task_table.rs`.

use std::sync::Arc;

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use sea_orm::{ConnectOptions, Database, DatabaseConnection, EntityTrait};

use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

use super::{
    Entity, Model, ScheduledTaskDbStore, ScheduledTaskField, ScheduledTaskFieldProblem,
    ScheduledTaskStoreError,
};
use crate::{
    ScheduledTaskCatalogEntry, ScheduledTaskClaimRenewal, ScheduledTaskClaimRequest,
    ScheduledTaskCompletion, ScheduledTaskKey, ScheduledTaskName, ScheduledTaskStore,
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
    )
    .await
    .expect("the tasks migrations run")
    .with_clock(Arc::new(clock.clone()));
    let store = ScheduledTaskDbStore::connect(&ready).expect("the store connects");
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

#[tokio::test]
async fn the_migrated_table_takes_the_first_entry() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert into the migrated table");

    assert_eq!(
        stored_task(&store).await.task_id,
        "com.astercosm.yggdrasil:audit-cleanup"
    );
}

/// The key is valid by construction; the display name is the one catalog value the store checks.
#[tokio::test]
async fn ensure_task_rejects_invalid_display_names() {
    let store = sqlite_store().await;

    let empty = store
        .ensure_task(ScheduledTaskCatalogEntry {
            display_name: " ",
            ..entry()
        })
        .await
        .expect_err("an empty display name is rejected");
    assert!(matches!(
        empty,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::DisplayName,
            problem: ScheduledTaskFieldProblem::Empty,
        }
    ));
    assert_eq!(
        empty.to_string(),
        "scheduled task display name must not be empty"
    );

    let too_long = store
        .ensure_task(ScheduledTaskCatalogEntry {
            display_name: "x".repeat(192).as_str(),
            ..entry()
        })
        .await
        .expect_err("a 192-byte display name is rejected");
    assert!(matches!(
        too_long,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::DisplayName,
            problem: ScheduledTaskFieldProblem::TooLong { max_bytes: 191 },
        }
    ));
    store
        .ensure_task(ScheduledTaskCatalogEntry {
            display_name: "x".repeat(191).as_str(),
            ..entry()
        })
        .await
        .expect("a 191-byte display name fits");
}

#[tokio::test]
async fn ensure_task_inserts_and_refreshes_display_name_without_resetting_schedule() {
    let store = sqlite_store().await;
    let first_run_at = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    store
        .at(first_run_at)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let inserted = stored_task(&store).await;
    assert_eq!(inserted.task_id, "com.astercosm.yggdrasil:audit-cleanup");
    assert_eq!(inserted.next_run_at, first_run_at);

    assert_eq!(inserted.created_at, first_run_at);
    assert_eq!(inserted.updated_at, first_run_at);

    let refreshed_at = first_run_at + ChronoDuration::hours(1);
    store
        .at(refreshed_at)
        .ensure_task(ScheduledTaskCatalogEntry {
            display_name: "Audit cleanup v2",
            ..entry()
        })
        .await
        .expect("scheduled task should refresh");
    let refreshed = stored_task(&store).await;
    assert_eq!(refreshed.display_name, "Audit cleanup v2");
    assert_eq!(refreshed.next_run_at, first_run_at);
    assert_eq!(refreshed.created_at, first_run_at);
    assert_eq!(refreshed.updated_at, refreshed_at);
}

#[tokio::test]
async fn claim_due_claims_once_until_completion_or_expiry() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");

    let claim = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");
    assert_eq!(claim.scheduled_at, now);

    let blocked = store
        .at(now + ChronoDuration::seconds(1))
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-b"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("standby claim should succeed");
    assert!(blocked.is_none());

    let reclaimed = store
        .at(now + ChronoDuration::seconds(31))
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-b"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("expired claim should be reclaimable")
        .expect("task should still be due");
    assert_eq!(reclaimed.owner_id, owner("runtime-b"));
}

#[tokio::test]
async fn claim_due_blocks_duplicate_fresh_claim_from_same_owner() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");

    let first = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("first claim should query")
        .expect("task should be due");
    assert_eq!(first.owner_id, owner("runtime-a"));

    let duplicate = store
        .at(now + ChronoDuration::seconds(1))
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("duplicate claim should query");
    assert!(duplicate.is_none());
}

#[tokio::test]
async fn claim_due_skips_not_due_and_rejects_zero_ttl() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now + ChronoDuration::minutes(5))
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");

    let not_due = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("not-due claim check should succeed");
    assert!(not_due.is_none());

    let zero_ttl = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::ZERO,
        })
        .await
        .expect_err("zero TTL should be rejected");
    assert!(matches!(
        zero_ttl,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::ClaimTtl,
            problem: ScheduledTaskFieldProblem::Zero,
        }
    ));
    assert_eq!(
        zero_ttl.to_string(),
        "scheduled task claim TTL must not be zero"
    );
}

#[tokio::test]
async fn completing_claim_advances_next_run_and_clears_claim() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");
    let next_run_at = now + ChronoDuration::hours(1);

    assert!(
        store
            .complete_claim(ScheduledTaskCompletion {
                claim,
                finished_at: now + ChronoDuration::seconds(5),
                next_run_at,
            })
            .await
            .expect("completion should succeed")
    );

    let second = store
        .at(now + ChronoDuration::minutes(30))
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim check should succeed");
    assert!(second.is_none());
}

#[tokio::test]
async fn complete_claim_requires_matching_owner_and_claim_timestamp() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = owner("runtime-b");
    assert!(
        !store
            .complete_claim(ScheduledTaskCompletion {
                claim: wrong_owner,
                finished_at: now + ChronoDuration::seconds(5),
                next_run_at: now + ChronoDuration::hours(1),
            })
            .await
            .expect("wrong owner completion should query")
    );

    let mut wrong_claim_time = claim;
    wrong_claim_time.claimed_at += ChronoDuration::seconds(1);
    assert!(
        !store
            .complete_claim(ScheduledTaskCompletion {
                claim: wrong_claim_time,
                finished_at: now + ChronoDuration::seconds(5),
                next_run_at: now + ChronoDuration::hours(1),
            })
            .await
            .expect("wrong claim timestamp completion should query")
    );
}

#[tokio::test]
async fn complete_claim_rejects_next_run_that_does_not_advance_schedule() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let error = store
        .complete_claim(ScheduledTaskCompletion {
            claim,
            finished_at: now + ChronoDuration::seconds(5),
            next_run_at: now,
        })
        .await
        .expect_err("non-advancing next run should be rejected");

    assert!(matches!(
        error,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::NextRunAt,
            problem: ScheduledTaskFieldProblem::NotAfterScheduledAt,
        }
    ));
    assert_eq!(
        error.to_string(),
        "scheduled task next run must be after the claimed scheduled time"
    );
}

#[tokio::test]
async fn renew_claim_extends_expiry_and_blocks_reclaim_while_fresh() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    // Renew near the end of the original window: expiry moves to now+55.
    assert!(
        store
            .at(now + ChronoDuration::seconds(25))
            .renew_claim(ScheduledTaskClaimRenewal {
                claim: &claim,
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("renewal should succeed")
    );

    // Past the original expiry, the renewed claim still blocks other runtimes.
    let blocked = store
        .at(now + ChronoDuration::seconds(40))
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-b"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim check should succeed");
    assert!(blocked.is_none());

    // Past the renewed expiry, the firing is reclaimable again.
    let reclaimed = store
        .at(now + ChronoDuration::seconds(56))
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-b"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("expired claim should be reclaimable")
        .expect("task should still be due");
    assert_eq!(reclaimed.owner_id, owner("runtime-b"));
}

#[tokio::test]
async fn release_claim_requires_ownership_and_keeps_the_firing_due() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let (runtime_a, runtime_b) = (owner("runtime-a"), owner("runtime-b"));
    let request = |owner_id| ScheduledTaskClaimRequest {
        key: &KEY,
        owner_id,
        claim_ttl: std::time::Duration::from_secs(30),
    };
    let claim = store
        .at(now)
        .claim_due(request(&runtime_a))
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = owner("runtime-b");
    let mut wrong_claim_time = claim.clone();
    wrong_claim_time.claimed_at += ChronoDuration::seconds(1);
    for stale in [&wrong_owner, &wrong_claim_time] {
        assert!(!store.at(now).release_claim(stale).await.expect("release"));
    }
    assert!(
        store
            .at(now)
            .claim_due(request(&runtime_b))
            .await
            .expect("claim")
            .is_none(),
        "a stale release must not clear the live claim"
    );

    assert!(store.at(now).release_claim(&claim).await.expect("release"));
    let row = Entity::find_by_id(claim.key.id())
        .one(&store.db)
        .await
        .expect("row")
        .expect("row exists");
    assert_eq!(row.next_run_at, claim.scheduled_at, "the firing stays due");
    assert_eq!(row.claim_owner_id, None);
    // Another runtime claims the same firing at once, long before the old
    // claim's 30s TTL would have expired.
    let taken = store
        .at(now + ChronoDuration::seconds(1))
        .claim_due(request(&runtime_b))
        .await
        .expect("claim")
        .expect("released firing is claimable");
    assert_eq!(taken.scheduled_at, claim.scheduled_at);
    // The old owner's late release cannot clear the new claim.
    assert!(!store.at(now).release_claim(&claim).await.expect("release"));
}

/// Delegates to the DB store and cancels the runner's token during the
/// claim, like a lease deadline or shutdown arriving between the claim and
/// the task body.
#[derive(Clone)]
struct CancelDuringClaim {
    inner: ScheduledTaskDbStore,
    token: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
impl ScheduledTaskStore for CancelDuringClaim {
    type Error = ScheduledTaskStoreError;

    async fn ensure_scheduled_task(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
    ) -> Result<(), Self::Error> {
        self.inner.ensure_scheduled_task(entry).await
    }

    async fn claim_scheduled_task(
        &self,
        request: ScheduledTaskClaimRequest<'_>,
    ) -> Result<Option<crate::ScheduledTaskClaim>, Self::Error> {
        let claim = self.inner.claim_scheduled_task(request).await;
        self.token.cancel();
        claim
    }

    async fn renew_scheduled_task_claim(
        &self,
        renewal: ScheduledTaskClaimRenewal<'_>,
    ) -> Result<bool, Self::Error> {
        self.inner.renew_scheduled_task_claim(renewal).await
    }

    async fn release_scheduled_task_claim(
        &self,
        claim: &crate::ScheduledTaskClaim,
    ) -> Result<bool, Self::Error> {
        self.inner.release_scheduled_task_claim(claim).await
    }

    async fn complete_scheduled_task(
        &self,
        completion: ScheduledTaskCompletion,
    ) -> Result<bool, Self::Error> {
        self.inner.complete_scheduled_task(completion).await
    }
}

#[tokio::test]
async fn a_firing_claimed_just_before_shutdown_is_picked_up_by_the_next_runner() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::{RecordedTaskHooks, ScheduledPeriodicTask, run_scheduled_periodic_task};
    use tokio_util::sync::CancellationToken;

    let store = sqlite_store().await;
    // The runners date bodies with the product's clock, the one the store reads.
    let clock = store.clock.clone();
    let runs: Arc<std::sync::Mutex<Vec<&'static str>>> = Arc::default();

    let task =
        |name: &'static str, shutdown: CancellationToken, store, completed: Arc<AtomicUsize>| {
            let runs = runs.clone();
            ScheduledPeriodicTask {
                name: "audit-cleanup",
                key: KEY.clone(),
                display_name: "Audit cleanup",
                owner_id: owner(name),
                claim_ttl: std::time::Duration::from_secs(30),
                interval_fn: |(): &()| std::time::Duration::from_mins(1),
                jitter_cap: None,
                shutdown_token: shutdown.clone(),
                state: (),
                store,
                clock: Arc::new(clock.clone()),
                hooks: RecordedTaskHooks::new(
                    move |()| {
                        let runs = runs.clone();
                        async move {
                            runs.lock().expect("runs").push(name);
                            "ok"
                        }
                    },
                    |_| "panic",
                    move |(), _name, _claim, _started, _finished, _outcome| {
                        let completed = completed.clone();
                        let shutdown = shutdown.clone();
                        async move {
                            completed.fetch_add(1, Ordering::SeqCst);
                            shutdown.cancel();
                        }
                    },
                ),
            }
        };

    // Runner A claims the firing, then sees its runtime cancelled before
    // the body starts.
    let shutdown_a = CancellationToken::new();
    let completed_a = Arc::new(AtomicUsize::new(0));
    run_scheduled_periodic_task(task(
        "runtime-a",
        shutdown_a.clone(),
        CancelDuringClaim {
            inner: store.store.clone(),
            token: shutdown_a,
        },
        completed_a.clone(),
    ))
    .await;
    assert!(
        runs.lock().expect("runs").is_empty(),
        "A never started the body"
    );

    // Runner B, the next leader, runs the same firing immediately instead
    // of waiting 30s for A's claim to expire (bounded well below that TTL;
    // otherwise B would sleep its interval and the claim would expire).
    let completed_b = Arc::new(AtomicUsize::new(0));
    let runner_b = run_scheduled_periodic_task(task(
        "runtime-b",
        CancellationToken::new(),
        // Same wrapper type; its token is a throwaway, so B is not cancelled.
        CancelDuringClaim {
            inner: store.store.clone(),
            token: CancellationToken::new(),
        },
        completed_b.clone(),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(5), runner_b)
        .await
        .expect("B runs the released firing without waiting for the claim TTL");
    assert_eq!(*runs.lock().expect("runs"), vec!["runtime-b"]);
    assert_eq!(completed_a.load(Ordering::SeqCst), 0);
    assert_eq!(completed_b.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn renew_claim_requires_matching_owner_and_claim_timestamp() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = owner("runtime-b");
    assert!(
        !store
            .at(now + ChronoDuration::seconds(10))
            .renew_claim(ScheduledTaskClaimRenewal {
                claim: &wrong_owner,
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("wrong owner renewal should query")
    );

    let mut wrong_claim_time = claim.clone();
    wrong_claim_time.claimed_at += ChronoDuration::seconds(1);
    assert!(
        !store
            .at(now + ChronoDuration::seconds(10))
            .renew_claim(ScheduledTaskClaimRenewal {
                claim: &wrong_claim_time,
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("wrong claim timestamp renewal should query")
    );
}

#[tokio::test]
async fn renew_claim_after_expiry_without_contestation_revives_claim() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    // The ownership row is untouched past expiry, so a stalled worker that
    // recovers before anyone reclaims resumes its own claim instead of
    // abandoning the firing to a duplicate execution.
    assert!(
        store
            .at(now + ChronoDuration::seconds(40))
            .renew_claim(ScheduledTaskClaimRenewal {
                claim: &claim,
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("late renewal should succeed while the row is uncontested")
    );
}

#[tokio::test]
async fn renew_claim_rejects_zero_ttl() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_due(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let error = store
        .at(now + ChronoDuration::seconds(10))
        .renew_claim(ScheduledTaskClaimRenewal {
            claim: &claim,
            claim_ttl: std::time::Duration::ZERO,
        })
        .await
        .expect_err("zero TTL renewal should be rejected");
    assert!(matches!(
        error,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::ClaimTtl,
            problem: ScheduledTaskFieldProblem::Zero,
        }
    ));
}

/// Every call reads the store's own clock: a reading no backend stores is refused before anything
/// is written, and a claim whose expiry would pass the latest storable time is refused too.
#[tokio::test]
async fn calls_read_the_store_clock_and_refuse_an_unstorable_time() {
    use aster_forge_utils::time::{LATEST_STORABLE, TimestampProblem};

    let store = sqlite_store().await;
    let before_epoch = DateTime::UNIX_EPOCH - ChronoDuration::microseconds(1);
    let refused = store
        .at(before_epoch)
        .ensure_task(entry())
        .await
        .expect_err("a pre-epoch reading");
    assert!(matches!(
        refused,
        ScheduledTaskStoreError::Clock(TimestampProblem::BeforeUnixEpoch)
    ));
    assert!(
        Entity::find_by_id(KEY.id())
            .one(&store.db)
            .await
            .expect("query")
            .is_none(),
        "nothing was written"
    );

    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_task(entry())
        .await
        .expect("scheduled task should insert");
    let runtime_a = owner("runtime-a");
    let request = |claim_ttl| ScheduledTaskClaimRequest {
        key: &KEY,
        owner_id: &runtime_a,
        claim_ttl,
    };
    assert!(matches!(
        store
            .at(before_epoch)
            .claim_due(request(std::time::Duration::from_secs(30)))
            .await,
        Err(ScheduledTaskStoreError::Clock(
            TimestampProblem::BeforeUnixEpoch
        ))
    ));
    // At the last storable microsecond nothing is left for a claim of one more.
    let latest = (LATEST_STORABLE - now).to_std().expect("a positive span");
    assert!(matches!(
        store
            .at(now)
            .claim_due(request(latest + std::time::Duration::from_micros(1)))
            .await,
        Err(ScheduledTaskStoreError::ClaimExpiryOverflow)
    ));
    let claim = store
        .at(now)
        .claim_due(request(latest))
        .await
        .expect("a claim expiring at the latest storable time")
        .expect("due");
    assert_eq!(claim.claimed_at, now);
    assert_eq!(claim.claim_expires_at, LATEST_STORABLE);
    assert_eq!(
        stored_task(&store).await.claim_expires_at,
        Some(LATEST_STORABLE)
    );
}
/// A TTL below the stored precision rounds up: the claim ends one microsecond after the
/// reading, exactly like a one-microsecond TTL, so another runtime claiming at the same reading
/// stays out and one a microsecond later takes over.
#[tokio::test]
async fn a_sub_microsecond_claim_ttl_rounds_up_and_still_excludes() {
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    for ttl in [
        std::time::Duration::from_nanos(1),
        std::time::Duration::from_micros(1),
    ] {
        let store = sqlite_store().await;
        store
            .at(now)
            .ensure_task(entry())
            .await
            .expect("scheduled task should insert");
        let (runtime_a, runtime_b) = (owner("runtime-a"), owner("runtime-b"));
        let request = |owner_id| ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id,
            claim_ttl: ttl,
        };
        let claim = store
            .at(now)
            .claim_due(request(&runtime_a))
            .await
            .expect("claim")
            .expect("due");
        assert_eq!(
            claim.claim_expires_at,
            now + ChronoDuration::microseconds(1),
            "{ttl:?}"
        );
        assert!(
            store
                .at(now)
                .claim_due(request(&runtime_b))
                .await
                .expect("claim")
                .is_none(),
            "{ttl:?}: the claim excludes others at the same reading"
        );
        assert!(
            store
                .at(now + ChronoDuration::microseconds(1))
                .claim_due(request(&runtime_b))
                .await
                .expect("claim")
                .is_some(),
            "{ttl:?}: taken over once it has expired"
        );
    }
}

/// A database failure keeps Forge's classification as the source, and the display text names
/// the operation, not the driver message.
#[test]
fn database_errors_are_sources_not_display_text() {
    use std::error::Error as _;
    let error = ScheduledTaskStoreError::from(aster_forge_db::DbError::from(
        sea_orm::DbErr::Custom("driver says no".to_owned()),
    ));
    assert_eq!(
        error.to_string(),
        "the scheduled task database operation failed"
    );
    assert!(matches!(error, ScheduledTaskStoreError::Database(_)));
    // The driver text stays inside the `DriverError`: not in `Debug`, nor in any source (#261).
    assert!(error.source().is_some());
    let shown = rendered(&error);
    assert!(!shown.contains("driver says no"), "{shown}");
    assert!(
        ScheduledTaskStoreError::ClaimExpiryOverflow
            .source()
            .is_none()
    );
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
