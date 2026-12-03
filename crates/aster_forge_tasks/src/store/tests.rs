//! Store tests on `SQLite`, over the table the domain's migrations create, through the inherent
//! methods (which return the row). The startup contract and the facade run on every backend in
//! `tests/scheduled_task_table.rs`.

use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use sea_orm::{ConnectOptions, Database, DatabaseConnection, EntityTrait};

use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

use super::{
    Entity, ScheduledTaskDbStore, ScheduledTaskField, ScheduledTaskFieldProblem,
    ScheduledTaskStoreError,
};
use crate::{
    ScheduledTaskCatalogEntry, ScheduledTaskClaimRenewal, ScheduledTaskClaimRequest,
    ScheduledTaskCompletion, ScheduledTaskStore,
};

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// One in-memory `SQLite` database (a single connection, so every handle sees it) migrated by
/// this domain's entries, and the store connected from the result.
async fn sqlite_store() -> ScheduledTaskDbStore {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options)
        .await
        .expect("sqlite memory database should connect");
    store_on(&db).await
}

async fn store_on(db: &DatabaseConnection) -> ScheduledTaskDbStore {
    let ready = run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-tasks-store-test"),
    )
    .await
    .expect("the tasks migrations run");
    ScheduledTaskDbStore::connect(&ready).expect("the store connects")
}

fn entry(first_run_at: chrono::DateTime<Utc>) -> ScheduledTaskCatalogEntry<'static> {
    ScheduledTaskCatalogEntry {
        namespace: "aster_yggdrasil",
        task_name: "audit-cleanup",
        display_name: "Audit cleanup",
        first_run_at,
    }
}

#[tokio::test]
async fn the_migrated_table_takes_the_first_entry() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    let inserted = store
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert into the migrated table");

    assert_eq!(inserted.task_id, "aster_yggdrasil:audit-cleanup");
}

#[tokio::test]
async fn ensure_task_rejects_invalid_catalog_values() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    let empty = store
        .ensure_task(ScheduledTaskCatalogEntry {
            namespace: " ",
            ..entry(now)
        })
        .await
        .expect_err("empty namespace should be rejected");
    assert!(matches!(
        empty,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::Namespace,
            problem: ScheduledTaskFieldProblem::Empty,
        }
    ));
    assert_eq!(
        empty.to_string(),
        "scheduled task namespace must not be empty"
    );

    let too_long = store
        .ensure_task(ScheduledTaskCatalogEntry {
            task_name: "x".repeat(129).as_str(),
            ..entry(now)
        })
        .await
        .expect_err("long task name should be rejected");
    assert!(matches!(
        too_long,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::TaskName,
            problem: ScheduledTaskFieldProblem::TooLong { max_bytes: 128 },
        }
    ));
    assert_eq!(
        too_long.to_string(),
        "scheduled task name must be at most 128 bytes"
    );

    // Exactly at the limit is accepted; the combined id limit is checked separately.
    store
        .ensure_task(ScheduledTaskCatalogEntry {
            namespace: "n",
            task_name: "x".repeat(128).as_str(),
            ..entry(now)
        })
        .await
        .expect("a 128-byte task name fits");
    let id_too_long = store
        .ensure_task(ScheduledTaskCatalogEntry {
            namespace: "x".repeat(63).as_str(),
            task_name: "x".repeat(128).as_str(),
            ..entry(now)
        })
        .await
        .expect_err("a 192-byte task id is refused");
    assert!(matches!(
        id_too_long,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::TaskId,
            problem: ScheduledTaskFieldProblem::TooLong { max_bytes: 191 },
        }
    ));
}

#[tokio::test]
async fn ensure_task_inserts_and_refreshes_display_name_without_resetting_schedule() {
    let store = sqlite_store().await;
    let first_run_at = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    let inserted = store
        .ensure_task(entry(first_run_at))
        .await
        .expect("scheduled task should insert");
    assert_eq!(inserted.task_id, "aster_yggdrasil:audit-cleanup");
    assert_eq!(inserted.next_run_at, first_run_at);

    let refreshed = store
        .ensure_task(ScheduledTaskCatalogEntry {
            display_name: "Audit cleanup v2",
            first_run_at: first_run_at + ChronoDuration::hours(1),
            ..entry(first_run_at)
        })
        .await
        .expect("scheduled task should refresh");
    assert_eq!(refreshed.display_name, "Audit cleanup v2");
    assert_eq!(refreshed.next_run_at, first_run_at);
}

#[tokio::test]
async fn claim_due_claims_once_until_completion_or_expiry() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");

    let claim = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");
    assert_eq!(claim.scheduled_at, now);

    let blocked = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-b",
            now: now + ChronoDuration::seconds(1),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("standby claim should succeed");
    assert!(blocked.is_none());

    let reclaimed = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-b",
            now: now + ChronoDuration::seconds(31),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("expired claim should be reclaimable")
        .expect("task should still be due");
    assert_eq!(reclaimed.owner_id, "runtime-b");
}

#[tokio::test]
async fn claim_due_blocks_duplicate_fresh_claim_from_same_owner() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");

    let first = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("first claim should query")
        .expect("task should be due");
    assert_eq!(first.owner_id, "runtime-a");

    let duplicate = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now: now + ChronoDuration::seconds(1),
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
        .ensure_task(entry(now + ChronoDuration::minutes(5)))
        .await
        .expect("scheduled task should insert");

    let not_due = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("not-due claim check should succeed");
    assert!(not_due.is_none());

    let zero_ttl = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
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
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");
    let claim = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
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
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now: now + ChronoDuration::minutes(30),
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
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");
    let claim = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = "runtime-b".to_string();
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
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");
    let claim = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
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
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");
    let claim = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    // Renew near the end of the original window: expiry moves to now+55.
    assert!(
        store
            .renew_claim(ScheduledTaskClaimRenewal {
                claim: &claim,
                now: now + ChronoDuration::seconds(25),
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("renewal should succeed")
    );

    // Past the original expiry, the renewed claim still blocks other runtimes.
    let blocked = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-b",
            now: now + ChronoDuration::seconds(40),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim check should succeed");
    assert!(blocked.is_none());

    // Past the renewed expiry, the firing is reclaimable again.
    let reclaimed = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-b",
            now: now + ChronoDuration::seconds(56),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("expired claim should be reclaimable")
        .expect("task should still be due");
    assert_eq!(reclaimed.owner_id, "runtime-b");
}

#[tokio::test]
async fn release_claim_requires_ownership_and_keeps_the_firing_due() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");
    let request = |owner_id, now| ScheduledTaskClaimRequest {
        namespace: "aster_yggdrasil",
        task_name: "audit-cleanup",
        owner_id,
        now,
        claim_ttl: std::time::Duration::from_secs(30),
    };
    let claim = store
        .claim_due(request("runtime-a", now))
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = "runtime-b".to_string();
    let mut wrong_claim_time = claim.clone();
    wrong_claim_time.claimed_at += ChronoDuration::seconds(1);
    for stale in [&wrong_owner, &wrong_claim_time] {
        assert!(!store.release_claim(stale, now).await.expect("release"));
    }
    assert!(
        store
            .claim_due(request("runtime-b", now))
            .await
            .expect("claim")
            .is_none(),
        "a stale release must not clear the live claim"
    );

    assert!(store.release_claim(&claim, now).await.expect("release"));
    let row = Entity::find_by_id(claim.task_id.clone())
        .one(&store.db)
        .await
        .expect("row")
        .expect("row exists");
    assert_eq!(row.next_run_at, claim.scheduled_at, "the firing stays due");
    assert_eq!(row.claim_owner_id, None);
    // Another runtime claims the same firing at once, long before the old
    // claim's 30s TTL would have expired.
    let taken = store
        .claim_due(request("runtime-b", now + ChronoDuration::seconds(1)))
        .await
        .expect("claim")
        .expect("released firing is claimable");
    assert_eq!(taken.scheduled_at, claim.scheduled_at);
    // The old owner's late release cannot clear the new claim.
    assert!(!store.release_claim(&claim, now).await.expect("release"));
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
        now: chrono::DateTime<Utc>,
    ) -> Result<bool, Self::Error> {
        self.inner.release_scheduled_task_claim(claim, now).await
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
    let runs: Arc<std::sync::Mutex<Vec<&'static str>>> = Arc::default();

    let task =
        |owner: &'static str, shutdown: CancellationToken, store, completed: Arc<AtomicUsize>| {
            let runs = runs.clone();
            ScheduledPeriodicTask {
                name: "audit-cleanup",
                namespace: "aster_yggdrasil",
                task_name: "audit-cleanup",
                display_name: "Audit cleanup",
                owner_id: owner.to_string(),
                claim_ttl: std::time::Duration::from_secs(30),
                interval_fn: |(): &()| std::time::Duration::from_mins(1),
                jitter_cap: None,
                shutdown_token: shutdown.clone(),
                state: (),
                store,
                hooks: RecordedTaskHooks::new(
                    move |()| {
                        let runs = runs.clone();
                        async move {
                            runs.lock().expect("runs").push(owner);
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
            inner: store.clone(),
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
            inner: store.clone(),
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
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");
    let claim = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = "runtime-b".to_string();
    assert!(
        !store
            .renew_claim(ScheduledTaskClaimRenewal {
                claim: &wrong_owner,
                now: now + ChronoDuration::seconds(10),
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("wrong owner renewal should query")
    );

    let mut wrong_claim_time = claim.clone();
    wrong_claim_time.claimed_at += ChronoDuration::seconds(1);
    assert!(
        !store
            .renew_claim(ScheduledTaskClaimRenewal {
                claim: &wrong_claim_time,
                now: now + ChronoDuration::seconds(10),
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
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");
    let claim = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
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
            .renew_claim(ScheduledTaskClaimRenewal {
                claim: &claim,
                now: now + ChronoDuration::seconds(40),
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
        .ensure_task(entry(now))
        .await
        .expect("scheduled task should insert");
    let claim = store
        .claim_due(ScheduledTaskClaimRequest {
            namespace: "aster_yggdrasil",
            task_name: "audit-cleanup",
            owner_id: "runtime-a",
            now,
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let error = store
        .renew_claim(ScheduledTaskClaimRenewal {
            claim: &claim,
            now: now + ChronoDuration::seconds(10),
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

/// A database failure keeps Forge's classification as the source, and the display text names
/// the operation, not the driver message.
#[test]
fn database_errors_are_sources_not_display_text() {
    use std::error::Error as _;
    let error = ScheduledTaskStoreError::from(aster_forge_db::DbError::database_operation(
        "driver says no",
    ));
    assert_eq!(
        error.to_string(),
        "the scheduled task database operation failed"
    );
    assert!(matches!(error, ScheduledTaskStoreError::Database(_)));
    assert!(
        error
            .source()
            .is_some_and(|source| source.to_string().contains("driver says no"))
    );
    assert!(
        ScheduledTaskStoreError::ClaimExpiryOverflow
            .source()
            .is_none()
    );
}
