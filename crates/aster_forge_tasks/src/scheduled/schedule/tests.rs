use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use tokio_util::sync::CancellationToken;

use super::{
    LeasedScheduledRuntimeConfig, ScheduledPeriodicTask, ScheduledRuntimeTaskGroup,
    ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRequest,
    ScheduledTaskCompletion, ScheduledTaskStore, run_scheduled_claim_renewal_loop,
    run_scheduled_periodic_task, scheduled_claim_renew_interval,
};
use crate::{RecordedTaskHooks, RegisteredRuntimeTaskKind, ScheduledTaskKey, ScheduledTaskName};
use aster_forge_utils::reverse_dns::ReverseDns;

/// The runtime id of test owner `name`: `runtime-`, the hex of `name`'s bytes, zero-padded to 32
/// digits (names up to 16 bytes), so distinct names are distinct ids.
pub(super) fn owner(name: &str) -> aster_forge_utils::id::RuntimeId {
    let hex: String = name
        .bytes()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect();
    assert!(hex.len() <= 32, "test owner name too long: {name}");
    aster_forge_utils::id::RuntimeId::parse(&format!("runtime-{hex:0<32}"))
        .expect("a valid runtime id")
}

/// The wall-clock time the test clocks start at.
pub(super) fn test_start() -> chrono::DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000, 0)
        .single()
        .expect("a valid time")
}

fn test_clock() -> aster_forge_db::clock::Clock {
    aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::ManualClock::new(
        test_start(),
    )))
}

pub(super) fn test_key() -> ScheduledTaskKey {
    ScheduledTaskKey::new(
        ReverseDns::new("com.astercosm.test"),
        ScheduledTaskName::new("cleanup"),
    )
}

#[derive(Clone)]
struct MemoryScheduleStore {
    calls: Arc<AtomicUsize>,
    completions: Arc<AtomicUsize>,
    renewals: Arc<AtomicUsize>,
    renewal_script: Arc<Mutex<std::collections::VecDeque<Result<bool, std::io::Error>>>>,
    /// Cancelled while a claim is in flight, like a lease deadline passing mid-claim.
    cancel_during_claim: Arc<Mutex<Option<CancellationToken>>>,
    /// Cancelled while the catalog row is being ensured.
    cancel_during_ensure: Arc<Mutex<Option<CancellationToken>>>,
    /// Claims released because their body never started.
    released_claims: Arc<Mutex<Vec<ScheduledTaskClaim>>>,
    /// The store's clock, which the runner also reads.
    clock: aster_forge_db::clock::Clock,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "The scheduled task interval callback receives shared state by reference; this fixture uses unit state."
)]
fn test_interval(_: &()) -> std::time::Duration {
    std::time::Duration::from_mins(1)
}

#[derive(Clone)]
struct AlwaysAcquireLeaseStore {
    acquired: Arc<AtomicUsize>,
    released: Arc<AtomicUsize>,
}

impl AlwaysAcquireLeaseStore {
    fn new() -> Self {
        Self {
            acquired: Arc::new(AtomicUsize::new(0)),
            released: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl aster_forge_runtime::RuntimeLeaseStore for AlwaysAcquireLeaseStore {
    type Error = std::io::Error;

    async fn try_acquire(
        &self,
        _claim: aster_forge_runtime::RuntimeLeaseClaim<'_>,
    ) -> Result<aster_forge_runtime::RuntimeLeaseAcquire, Self::Error> {
        let generation = self.acquired.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(aster_forge_runtime::RuntimeLeaseAcquire::Acquired {
            generation: i64::try_from(generation).unwrap(),
        })
    }

    async fn renew(
        &self,
        _fence: &aster_forge_runtime::RuntimeLeaseFence,
        _ttl: std::time::Duration,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }

    async fn release(
        &self,
        _fence: &aster_forge_runtime::RuntimeLeaseFence,
    ) -> Result<(), Self::Error> {
        self.released.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestRuntimeTask {
    Cleanup,
}

impl RegisteredRuntimeTaskKind for TestRuntimeTask {
    fn wire_value(self) -> &'static ScheduledTaskName {
        static CLEANUP: ScheduledTaskName = ScheduledTaskName::new("cleanup");
        &CLEANUP
    }

    fn display_name(self) -> &'static str {
        "Cleanup"
    }

    fn from_wire_value(value: &str) -> Option<Self> {
        (value == "cleanup").then_some(Self::Cleanup)
    }
}

#[async_trait]
impl ScheduledTaskStore for MemoryScheduleStore {
    type Error = std::io::Error;

    fn clock(&self) -> &aster_forge_db::clock::Clock {
        &self.clock
    }

    async fn ensure_scheduled_task(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
    ) -> Result<bool, Self::Error> {
        assert_eq!(entry.key, &test_key());
        if let Some(token) = self
            .cancel_during_ensure
            .lock()
            .expect("ensure hook should lock")
            .take()
        {
            token.cancel();
        }
        Ok(false)
    }

    async fn claim_scheduled_task(
        &self,
        request: ScheduledTaskClaimRequest<'_>,
    ) -> Result<Option<ScheduledTaskClaim>, Self::Error> {
        if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(None);
        }
        if let Some(token) = self
            .cancel_during_claim
            .lock()
            .expect("claim hook should lock")
            .take()
        {
            token.cancel();
        }
        let now = test_start();
        Ok(Some(ScheduledTaskClaim {
            key: request.key.clone(),
            owner_id: request.owner_id.clone(),
            scheduled_at: now,
            claimed_at: now,
            claim_expires_at: now,
        }))
    }

    async fn renew_scheduled_task_claim(
        &self,
        renewal: super::ScheduledTaskClaimRenewal<'_>,
    ) -> Result<bool, Self::Error> {
        assert_eq!(renewal.claim.key.name().as_str(), "cleanup");
        assert!(!renewal.claim_ttl.is_zero());
        self.renewals.fetch_add(1, Ordering::SeqCst);
        let scripted = self
            .renewal_script
            .lock()
            .expect("renewal script should lock")
            .pop_front();
        scripted.unwrap_or(Ok(true))
    }

    async fn release_scheduled_task_claim(
        &self,
        claim: &ScheduledTaskClaim,
    ) -> Result<bool, Self::Error> {
        self.released_claims
            .lock()
            .expect("released claims should lock")
            .push(claim.clone());
        Ok(true)
    }

    async fn complete_scheduled_task(
        &self,
        completion: ScheduledTaskCompletion,
    ) -> Result<bool, Self::Error> {
        assert_eq!(completion.claim.key.name().as_str(), "cleanup");
        // The runner passes its measured finish and the task's interval, never a next due time:
        // the store derives that from its own reading.
        assert_eq!(completion.finished_at, test_start());
        assert_eq!(completion.interval, test_interval(&()));
        self.completions.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

fn memory_store() -> MemoryScheduleStore {
    MemoryScheduleStore {
        calls: Arc::new(AtomicUsize::new(0)),
        completions: Arc::new(AtomicUsize::new(0)),
        renewals: Arc::new(AtomicUsize::new(0)),
        renewal_script: Arc::new(Mutex::new(std::collections::VecDeque::new())),
        cancel_during_claim: Arc::new(Mutex::new(None)),
        cancel_during_ensure: Arc::new(Mutex::new(None)),
        released_claims: Arc::new(Mutex::new(Vec::new())),
        clock: test_clock(),
    }
}

#[tokio::test]
async fn no_claim_is_taken_when_the_runtime_is_cancelled_during_catalog_ensure() {
    let shutdown = CancellationToken::new();
    let store = memory_store();
    *store
        .cancel_during_ensure
        .lock()
        .expect("ensure hook should lock") = Some(shutdown.clone());
    let claims = store.calls.clone();
    let ran = Arc::new(AtomicUsize::new(0));
    let ran_for_task = ran.clone();

    run_scheduled_periodic_task(ScheduledPeriodicTask {
        name: "cleanup",
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: std::time::Duration::from_secs(30),
        interval_fn: test_interval,
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        state: (),
        store,
        hooks: RecordedTaskHooks::new(
            move |()| {
                let ran = ran_for_task.clone();
                async move {
                    ran.fetch_add(1, Ordering::SeqCst);
                    "ok"
                }
            },
            |_| "panic",
            |(), _name: &str, _claim, _started_at, _finished_at, _outcome| async {},
        ),
    })
    .await;

    assert_eq!(
        claims.load(Ordering::SeqCst),
        0,
        "no claim after cancellation"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn scheduled_body_does_not_start_when_the_runtime_is_cancelled_during_the_claim() {
    let shutdown = CancellationToken::new();
    let store = memory_store();
    *store
        .cancel_during_claim
        .lock()
        .expect("claim hook should lock") = Some(shutdown.clone());
    let completions = store.completions.clone();
    let renewals = store.renewals.clone();
    let released = store.released_claims.clone();
    let ran = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::new(AtomicUsize::new(0));
    let ran_for_task = ran.clone();
    let recorded_for_hook = recorded.clone();

    run_scheduled_periodic_task(ScheduledPeriodicTask {
        name: "cleanup",
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: std::time::Duration::from_secs(30),
        interval_fn: test_interval,
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        state: (),
        store,
        hooks: RecordedTaskHooks::new(
            move |()| {
                let ran = ran_for_task.clone();
                async move {
                    ran.fetch_add(1, Ordering::SeqCst);
                    "ok"
                }
            },
            |_| "panic",
            move |(), _name: &str, _claim, _started_at, _finished_at, _outcome| {
                let recorded = recorded_for_hook.clone();
                async move {
                    recorded.fetch_add(1, Ordering::SeqCst);
                }
            },
        ),
    })
    .await;

    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "no new work after cancellation"
    );
    assert_eq!(recorded.load(Ordering::SeqCst), 0);
    assert_eq!(renewals.load(Ordering::SeqCst), 0);
    assert_eq!(
        completions.load(Ordering::SeqCst),
        0,
        "the firing is not completed, so next_run_at does not advance"
    );
    let released = released.lock().expect("released claims should lock");
    assert_eq!(released.len(), 1, "the unstarted claim is released");
    assert_eq!(released[0].owner_id, owner("runtime-a"));
}

#[tokio::test]
async fn scheduled_periodic_task_claims_records_and_completes_one_due_run() {
    let shutdown = CancellationToken::new();
    let ran = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::new(AtomicUsize::new(0));
    let store = memory_store();
    let completions = store.completions.clone();
    let ran_for_task = ran.clone();
    let recorded_for_hook = recorded.clone();
    let shutdown_for_hook = shutdown.clone();

    run_scheduled_periodic_task(ScheduledPeriodicTask {
        name: "cleanup",
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: std::time::Duration::from_secs(30),
        interval_fn: test_interval,
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        state: (),
        store,
        hooks: RecordedTaskHooks::new(
            move |()| {
                let ran = ran_for_task.clone();
                async move {
                    ran.fetch_add(1, Ordering::SeqCst);
                    "ok"
                }
            },
            |_| "panic",
            move |(),
                  _name: &str,
                  claim: ScheduledTaskClaim,
                  _started_at,
                  _finished_at,
                  outcome| {
                let recorded = recorded_for_hook.clone();
                let shutdown = shutdown_for_hook.clone();
                async move {
                    assert_eq!(claim.key.name().as_str(), "cleanup");
                    assert_eq!(outcome, "ok");
                    recorded.fetch_add(1, Ordering::SeqCst);
                    shutdown.cancel();
                }
            },
        ),
    })
    .await;

    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert_eq!(recorded.load(Ordering::SeqCst), 1);
    assert_eq!(completions.load(Ordering::SeqCst), 1);
}

/// A start the clock cannot read skips only the outcome record: the firing still completes with
/// its finish, so it does not run again once its claim expires (#404).
#[tokio::test]
async fn an_unreadable_start_skips_the_record_but_still_completes() {
    let shutdown = CancellationToken::new();
    let recorded = Arc::new(AtomicUsize::new(0));
    let manual = aster_forge_utils::time::ManualClock::new(chrono::DateTime::<Utc>::UNIX_EPOCH);
    manual.advance(chrono::TimeDelta::seconds(-1));
    let store = MemoryScheduleStore {
        clock: aster_forge_db::clock::Clock::new(Arc::new(manual.clone())),
        ..memory_store()
    };
    let completions = store.completions.clone();
    let recorded_for_hook = recorded.clone();
    let shutdown_for_body = shutdown.clone();

    run_scheduled_periodic_task(ScheduledPeriodicTask {
        name: "cleanup",
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: std::time::Duration::from_secs(30),
        interval_fn: test_interval,
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        state: (),
        store,
        hooks: RecordedTaskHooks::new(
            move |()| {
                // The clock reads before the epoch at the start; the body fixes it.
                let (manual, shutdown) = (manual.clone(), shutdown_for_body.clone());
                async move {
                    manual.set(test_start());
                    shutdown.cancel();
                    "ok"
                }
            },
            |_| "panic",
            move |(), _name: &str, _claim, _started_at, _finished_at, _outcome| {
                let recorded = recorded_for_hook.clone();
                async move {
                    recorded.fetch_add(1, Ordering::SeqCst);
                }
            },
        ),
    })
    .await;

    assert_eq!(recorded.load(Ordering::SeqCst), 0, "no start, no record");
    assert_eq!(
        completions.load(Ordering::SeqCst),
        1,
        "the firing completed"
    );
}

#[tokio::test]
async fn scheduled_periodic_task_records_panic_outcome_and_completes_claim() {
    let shutdown = CancellationToken::new();
    let store = memory_store();
    let completions = store.completions.clone();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_for_hook = recorded.clone();
    let shutdown_for_hook = shutdown.clone();

    run_scheduled_periodic_task(ScheduledPeriodicTask {
        name: "cleanup",
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: std::time::Duration::from_secs(30),
        interval_fn: test_interval,
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        state: (),
        store,
        hooks: RecordedTaskHooks::new(
            move |()| async move {
                panic!("scheduled body failed");
                #[expect(
                    unreachable_code,
                    reason = "The test intentionally panics to exercise scheduled-task failure handling."
                )]
                "ok".to_string()
            },
            |message| format!("panic:{message}"),
            move |(), _name, _claim, _started_at, _finished_at, outcome| {
                let recorded = recorded_for_hook.clone();
                let shutdown = shutdown_for_hook.clone();
                async move {
                    recorded
                        .lock()
                        .expect("recorded outcomes should lock")
                        .push(outcome);
                    shutdown.cancel();
                }
            },
        ),
    })
    .await;

    assert_eq!(
        recorded
            .lock()
            .expect("recorded outcomes should lock")
            .as_slice(),
        ["panic:scheduled body failed"]
    );
    assert_eq!(completions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn scheduled_periodic_task_does_not_complete_claim_when_recorder_panics() {
    let shutdown = CancellationToken::new();
    let store = memory_store();
    let completions = store.completions.clone();

    run_scheduled_periodic_task(ScheduledPeriodicTask {
        name: "cleanup",
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: std::time::Duration::from_secs(30),
        interval_fn: test_interval,
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        state: (),
        store,
        hooks: RecordedTaskHooks::new(
            move |()| {
                let shutdown = shutdown.clone();
                async move {
                    shutdown.cancel();
                    "ok"
                }
            },
            |_| "panic",
            move |(), _name, _claim, _started_at, _finished_at, _outcome| async move {
                panic!("record failed");
            },
        ),
    })
    .await;

    assert_eq!(completions.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn leased_scheduled_runtime_group_runs_worker_and_scheduled_task() {
    let lease_store = AlwaysAcquireLeaseStore::new();
    let acquired = lease_store.acquired.clone();
    let released = lease_store.released.clone();
    let schedule_store = memory_store();
    let completions = schedule_store.completions.clone();
    let worker_runs = Arc::new(AtomicUsize::new(0));
    let scheduled_runs = Arc::new(AtomicUsize::new(0));
    let recorded_runs = Arc::new(AtomicUsize::new(0));
    let shutdown = CancellationToken::new();
    let status = crate::TaskRuntimeStatus::default();
    let instance = owner("instance");
    let config = LeasedScheduledRuntimeConfig::new(
        ReverseDns::new("com.astercosm.test"),
        ReverseDns::new("com.astercosm.test.background"),
        instance.clone(),
        lease_store,
        schedule_store,
        (),
        |_| "panic",
        {
            let recorded_runs = recorded_runs.clone();
            let shutdown = shutdown.clone();
            move |(), _name, claim: ScheduledTaskClaim, _started_at, _finished_at, outcome| {
                let recorded_runs = recorded_runs.clone();
                let shutdown = shutdown.clone();
                async move {
                    assert_eq!(claim.key.name().as_str(), "cleanup");
                    assert_eq!(outcome, "ok");
                    recorded_runs.fetch_add(1, Ordering::SeqCst);
                    shutdown.cancel();
                }
            }
        },
    )
    .status(status.clone())
    .claim_ttl(std::time::Duration::from_secs(30))
    .lease_ttl(std::time::Duration::from_secs(30))
    .lease_renew_interval(std::time::Duration::from_secs(10))
    .lease_standby_retry_interval(std::time::Duration::from_secs(5));
    let worker_runs_for_group = worker_runs.clone();
    let scheduled_runs_for_group = scheduled_runs.clone();
    let fences = Arc::new(Mutex::new(Vec::new()));
    let fences_for_group = fences.clone();

    config
        .run(
            shutdown.clone(),
            move |group: &mut ScheduledRuntimeTaskGroup<
                '_,
                TestRuntimeTask,
                (),
                _,
                _,
                _,
                &'static str,
            >| {
                fences_for_group
                    .lock()
                    .expect("fences should lock")
                    .push(group.lease_fence());
                let worker_runs = worker_runs_for_group.clone();
                group.singleton_worker(move |shutdown_token, ()| async move {
                    worker_runs.fetch_add(1, Ordering::SeqCst);
                    shutdown_token.cancelled().await;
                });
                let scheduled_runs = scheduled_runs_for_group.clone();
                group.scheduled(TestRuntimeTask::Cleanup, test_interval, None, move |()| {
                    let scheduled_runs = scheduled_runs.clone();
                    async move {
                        scheduled_runs.fetch_add(1, Ordering::SeqCst);
                        "ok"
                    }
                });
            },
        )
        .await;

    assert!(!status.is_running());
    assert!(!status.ready());

    assert_eq!(acquired.load(Ordering::SeqCst), 1);
    assert_eq!(released.load(Ordering::SeqCst), 1);
    let fences = fences.lock().expect("fences should lock");
    assert_eq!(fences.len(), 1);
    assert_eq!(fences[0].lease_id.as_str(), "com.astercosm.test.background");
    assert_eq!(fences[0].generation, 1);
    assert_eq!(
        fences[0].owner_id, instance,
        "the lease is held under the given id"
    );
    assert_eq!(worker_runs.load(Ordering::SeqCst), 1);
    assert_eq!(scheduled_runs.load(Ordering::SeqCst), 1);
    assert_eq!(recorded_runs.load(Ordering::SeqCst), 1);
    assert_eq!(completions.load(Ordering::SeqCst), 1);
}

fn test_claim() -> ScheduledTaskClaim {
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    ScheduledTaskClaim {
        key: test_key(),
        owner_id: owner("runtime-a"),
        scheduled_at: now,
        claimed_at: now,
        claim_expires_at: now,
    }
}

#[test]
fn claim_renew_interval_is_one_third_of_ttl_with_floor() {
    assert_eq!(
        scheduled_claim_renew_interval(std::time::Duration::from_mins(2)),
        std::time::Duration::from_secs(40)
    );
    assert_eq!(
        scheduled_claim_renew_interval(std::time::Duration::from_millis(30)),
        std::time::Duration::from_millis(10)
    );
    // A zero TTL never reaches the store, but the interval must not panic.
    assert_eq!(
        scheduled_claim_renew_interval(std::time::Duration::ZERO),
        std::time::Duration::from_millis(10)
    );
}

#[tokio::test]
async fn claim_renewal_loop_renews_until_stopped() {
    let store = memory_store();
    let renewals = store.renewals.clone();
    let stop = CancellationToken::new();

    let handle = tokio::spawn(run_scheduled_claim_renewal_loop(
        store,
        test_claim(),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(1),
        stop.clone(),
    ));

    while renewals.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    stop.cancel();
    handle.await.expect("renewal loop should stop cleanly");
    assert!(renewals.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn claim_renewal_loop_stops_when_claim_is_lost() {
    let store = memory_store();
    store
        .renewal_script
        .lock()
        .expect("renewal script should lock")
        .push_back(Ok(false));
    let renewals = store.renewals.clone();

    // Ok(false) means the ownership predicate no longer matches: the loop
    // must stop on its own instead of hammering a reclaimed row.
    run_scheduled_claim_renewal_loop(
        store,
        test_claim(),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(1),
        CancellationToken::new(),
    )
    .await;

    assert_eq!(renewals.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn claim_renewal_loop_retries_after_transient_errors() {
    let store = memory_store();
    {
        let mut script = store
            .renewal_script
            .lock()
            .expect("renewal script should lock");
        script.push_back(Err(std::io::Error::other(
            "database temporarily unavailable",
        )));
        script.push_back(Err(std::io::Error::other(
            "database temporarily unavailable",
        )));
    }
    let renewals = store.renewals.clone();
    let stop = CancellationToken::new();

    let handle = tokio::spawn(run_scheduled_claim_renewal_loop(
        store,
        test_claim(),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(1),
        stop.clone(),
    ));

    while renewals.load(Ordering::SeqCst) < 3 {
        tokio::task::yield_now().await;
    }
    stop.cancel();
    handle.await.expect("renewal loop should stop cleanly");
    assert!(renewals.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn scheduled_periodic_task_renews_claim_while_task_body_runs() {
    let shutdown = CancellationToken::new();
    let store = memory_store();
    let renewals = store.renewals.clone();
    let completions = store.completions.clone();
    let renewals_for_task = renewals.clone();
    let shutdown_for_hook = shutdown.clone();

    run_scheduled_periodic_task(ScheduledPeriodicTask {
        name: "cleanup",
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        // 30ms TTL derives a 10ms renewal interval, so a body that waits for
        // two renewals provably outlives the original claim window.
        claim_ttl: std::time::Duration::from_millis(30),
        interval_fn: test_interval,
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        state: (),
        store,
        hooks: RecordedTaskHooks::new(
            move |()| {
                let renewals = renewals_for_task.clone();
                async move {
                    tokio::time::timeout(std::time::Duration::from_secs(5), async move {
                        while renewals.load(Ordering::SeqCst) < 2 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("claim should be renewed while the task body runs");
                    "ok"
                }
            },
            |_| "panic",
            move |(), _name, _claim, _started_at, _finished_at, _outcome| {
                let shutdown = shutdown_for_hook.clone();
                async move {
                    shutdown.cancel();
                }
            },
        ),
    })
    .await;

    assert_eq!(completions.load(Ordering::SeqCst), 1);
    let renewed = renewals.load(Ordering::SeqCst);
    assert!(renewed >= 2);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        renewals.load(Ordering::SeqCst),
        renewed,
        "renewal loop must stop before the claim is completed"
    );
}
