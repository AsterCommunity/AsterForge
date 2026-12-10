//! Claiming, completing and releasing due firings.

use super::*;

#[tokio::test]
async fn claim_due_claims_once_until_completion_or_expiry() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");

    let claim = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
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
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-b"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("standby claim should succeed");
    assert!(blocked.is_none());

    let reclaimed = store
        .at(now + ChronoDuration::seconds(31))
        .claim_scheduled_task(ScheduledTaskClaimRequest {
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
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");

    let first = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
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
        .claim_scheduled_task(ScheduledTaskClaimRequest {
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
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");

    let not_due = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("not-due claim check should succeed");
    assert!(not_due.is_none());

    let zero_ttl = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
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

/// The completion is dated by the store's reading, not the runner's `finished_at`: the next run is
/// that reading plus the interval, `updated_at` is the reading, and `last_finished_at` keeps the
/// runner's measurement.
#[tokio::test]
async fn completing_claim_advances_next_run_and_clears_claim() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");
    let finished_at = now + ChronoDuration::seconds(5);
    let completed_at = now + ChronoDuration::seconds(20);

    assert!(
        store
            .at(completed_at)
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim,
                finished_at,
                interval: std::time::Duration::from_hours(1),
            })
            .await
            .expect("completion should succeed")
    );
    let row = stored_task(&store).await;
    let next_run_at = completed_at + ChronoDuration::hours(1);
    assert_eq!(
        row.next_run_at, next_run_at,
        "the store's reading plus the interval"
    );
    assert_eq!(row.updated_at, completed_at, "the store's reading");
    assert_eq!(
        row.last_finished_at,
        Some(finished_at),
        "the runner's measurement"
    );
    assert_eq!(row.claim_owner_id, None);
    assert_eq!(row.claim_expires_at, None);

    let request = ScheduledTaskClaimRequest {
        key: &KEY,
        owner_id: &owner("runtime-a"),
        claim_ttl: std::time::Duration::from_secs(30),
    };
    let early = store
        .at(next_run_at - ChronoDuration::microseconds(1))
        .claim_scheduled_task(request)
        .await
        .expect("claim check should succeed");
    assert!(
        early.is_none(),
        "not due before the reading plus the interval"
    );
    let due = store
        .at(next_run_at)
        .claim_scheduled_task(request)
        .await
        .expect("claim check should succeed")
        .expect("due at the reading plus the interval");
    assert_eq!(due.scheduled_at, next_run_at);
}

/// An interval is rounded up to whole microseconds, the stored precision, so the stored next run
/// is exactly what the store computed.
#[tokio::test]
async fn a_sub_microsecond_interval_rounds_up() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    assert!(
        store
            .at(now)
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim,
                finished_at: now,
                interval: std::time::Duration::from_nanos(1_500),
            })
            .await
            .expect("completion should succeed")
    );
    assert_eq!(
        stored_task(&store).await.next_run_at,
        now + ChronoDuration::microseconds(2)
    );
}

#[tokio::test]
async fn complete_claim_requires_matching_owner_and_claim_timestamp() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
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
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim: wrong_owner,
                finished_at: now + ChronoDuration::seconds(5),
                interval: std::time::Duration::from_hours(1),
            })
            .await
            .expect("wrong owner completion should query")
    );

    let mut wrong_claim_time = claim;
    wrong_claim_time.claimed_at += ChronoDuration::seconds(1);
    assert!(
        !store
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim: wrong_claim_time,
                finished_at: now + ChronoDuration::seconds(5),
                interval: std::time::Duration::from_hours(1),
            })
            .await
            .expect("wrong claim timestamp completion should query")
    );
}

/// A store whose clock reads behind the one that dated the firing, by more than the interval,
/// would make the completed firing due again at once: the completion is refused and the claim
/// is kept until it expires. A zero interval at an unchanged reading is refused the same way.
#[tokio::test]
async fn complete_claim_rejects_next_run_that_does_not_advance_schedule() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let refused = |reading: DateTime<Utc>, interval: std::time::Duration| {
        let store = store.clone();
        let claim = claim.clone();
        async move {
            store
                .at(reading)
                .complete_scheduled_task(ScheduledTaskCompletion {
                    claim,
                    finished_at: now + ChronoDuration::seconds(5),
                    interval,
                })
                .await
                .expect_err("non-advancing next run should be rejected")
        }
    };
    for error in [
        refused(
            now - ChronoDuration::hours(2),
            std::time::Duration::from_hours(1),
        )
        .await,
        refused(now, std::time::Duration::ZERO).await,
    ] {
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
    let row = stored_task(&store).await;
    assert_eq!(row.next_run_at, now, "nothing written");
    assert_eq!(row.claim_owner_id.as_deref(), Some(claim.owner_id.as_str()));

    let error = store
        .at(now)
        .complete_scheduled_task(ScheduledTaskCompletion {
            claim,
            finished_at: now,
            interval: std::time::Duration::MAX,
        })
        .await
        .expect_err("an interval past the storable range should be rejected");
    assert!(matches!(error, ScheduledTaskStoreError::NextRunOverflow));
    assert_eq!(
        stored_task(&store).await.next_run_at,
        now,
        "nothing written"
    );
}

#[tokio::test]
async fn renew_claim_extends_expiry_and_blocks_reclaim_while_fresh() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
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
            .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                claim: &claim,
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("renewal should succeed")
    );

    // Past the original expiry, the renewed claim still blocks other runtimes.
    let blocked = store
        .at(now + ChronoDuration::seconds(40))
        .claim_scheduled_task(ScheduledTaskClaimRequest {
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
        .claim_scheduled_task(ScheduledTaskClaimRequest {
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
        .ensure_scheduled_task(entry())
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
        .claim_scheduled_task(request(&runtime_a))
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = owner("runtime-b");
    let mut wrong_claim_time = claim.clone();
    wrong_claim_time.claimed_at += ChronoDuration::seconds(1);
    for stale in [&wrong_owner, &wrong_claim_time] {
        assert!(
            !store
                .at(now)
                .release_scheduled_task_claim(stale)
                .await
                .expect("release")
        );
    }
    assert!(
        store
            .at(now)
            .claim_scheduled_task(request(&runtime_b))
            .await
            .expect("claim")
            .is_none(),
        "a stale release must not clear the live claim"
    );

    assert!(
        store
            .at(now)
            .release_scheduled_task_claim(&claim)
            .await
            .expect("release")
    );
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
        .claim_scheduled_task(request(&runtime_b))
        .await
        .expect("claim")
        .expect("released firing is claimable");
    assert_eq!(taken.scheduled_at, claim.scheduled_at);
    // The old owner's late release cannot clear the new claim.
    assert!(
        !store
            .at(now)
            .release_scheduled_task_claim(&claim)
            .await
            .expect("release")
    );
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

    fn clock(&self) -> &aster_forge_db::clock::Clock {
        self.inner.clock()
    }

    async fn ensure_scheduled_task(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
    ) -> Result<bool, Self::Error> {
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

    use crate::RecordedTaskHooks;
    use crate::scheduled::schedule::{ScheduledPeriodicTask, run_scheduled_periodic_task};
    use tokio_util::sync::CancellationToken;

    let store = sqlite_store().await;
    // The runners date bodies with the store's own clock (ScheduledTaskStore::clock).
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

/// The outcome hook runs between the body's end and the completion. However long it takes, the
/// completion is dated when the store completes it: `updated_at` is that reading and the next run
/// is the reading plus the interval, while `last_finished_at` is when the body finished.
#[tokio::test]
async fn a_slow_outcome_hook_does_not_make_the_completion_stale() {
    use crate::RecordedTaskHooks;
    use crate::scheduled::schedule::{ScheduledPeriodicTask, run_scheduled_periodic_task};
    use tokio_util::sync::CancellationToken;

    let store = sqlite_store().await;
    let start = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    let clock = store.clock.clone();
    clock.set(start);
    let shutdown = CancellationToken::new();
    let (body_clock, hook_clock, hook_shutdown) = (clock.clone(), clock.clone(), shutdown.clone());

    run_scheduled_periodic_task(ScheduledPeriodicTask {
        name: "audit-cleanup",
        key: KEY.clone(),
        display_name: "Audit cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: std::time::Duration::from_secs(30),
        interval_fn: |(): &()| std::time::Duration::from_mins(1),
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        state: (),
        // The runner reads the store's own clock (`ScheduledTaskStore::clock`), the one `clock`
        // moves.
        store: store.store.clone(),
        hooks: RecordedTaskHooks::new(
            move |()| {
                let clock = body_clock.clone();
                async move {
                    clock.set(start + ChronoDuration::seconds(5));
                    "ok"
                }
            },
            |_| "panic",
            move |(), _name, _claim, _started, finished, _outcome| {
                let clock = hook_clock.clone();
                let shutdown = hook_shutdown.clone();
                async move {
                    assert_eq!(finished, start + ChronoDuration::seconds(5));
                    clock.set(finished + ChronoDuration::minutes(10));
                    shutdown.cancel();
                }
            },
        ),
    })
    .await;

    let row = stored_task(&store).await;
    let completed_at = start + ChronoDuration::seconds(5) + ChronoDuration::minutes(10);
    assert_eq!(
        row.last_finished_at,
        Some(start + ChronoDuration::seconds(5))
    );
    assert_eq!(row.updated_at, completed_at);
    assert_eq!(row.next_run_at, completed_at + ChronoDuration::minutes(1));
    assert_eq!(row.claim_owner_id, None);
}
