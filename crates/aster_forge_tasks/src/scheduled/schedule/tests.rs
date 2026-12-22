#![expect(
    clippy::indexing_slicing,
    clippy::significant_drop_in_scrutinee,
    reason = "test code: a panic fails the test"
)]
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_runtime::FencedWrite;

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use tokio_util::sync::CancellationToken;

use super::ScheduledTaskEnsured;
use super::run::{run_scheduled_claim_renewal_loop, scheduled_claim_renew_interval};
use super::{
    ScheduledPeriodicTask, ScheduledTaskCatalogEntry, ScheduledTaskClaim,
    ScheduledTaskClaimRequest, ScheduledTaskCompletion, ScheduledTaskStore,
    run_scheduled_periodic_task,
};
use crate::{ScheduledRunOutcome, ScheduledTaskKey, ScheduledTaskName};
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
    renewals: Arc<AtomicUsize>,
    /// When each renewal started, on tokio's clock, for the tick-schedule tests.
    renewed_at: Arc<Mutex<Vec<tokio::time::Instant>>>,
    /// A delay each renewal call sleeps before answering, popped in call order.
    renewal_delay: Arc<Mutex<std::collections::VecDeque<Duration>>>,
    renewal_script: Arc<Mutex<std::collections::VecDeque<Result<FencedWrite, std::io::Error>>>>,
    /// Cancelled while a claim is in flight, like a lease deadline passing mid-claim.
    cancel_during_claim: Arc<Mutex<Option<CancellationToken>>>,
    /// Cancelled while the catalog row is being ensured.
    cancel_during_ensure: Arc<Mutex<Option<CancellationToken>>>,
    /// Claims released because their body never started.
    released_claims: Arc<Mutex<Vec<ScheduledTaskClaim>>>,
    /// The completions the runner sent.
    completed: Arc<Mutex<Vec<ScheduledTaskCompletion>>>,
    /// The store's clock, which the runner also reads.
    clock: aster_forge_db::clock::Clock,
}

impl MemoryScheduleStore {
    fn completed(&self) -> Vec<ScheduledTaskCompletion> {
        self.completed
            .lock()
            .expect("completions should lock")
            .clone()
    }
}

pub(super) const TEST_INTERVAL: Duration = Duration::from_mins(1);

#[async_trait]
impl ScheduledTaskStore for MemoryScheduleStore {
    type Error = std::io::Error;

    fn clock(&self) -> &aster_forge_db::clock::Clock {
        &self.clock
    }

    async fn ensure_scheduled_task(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
    ) -> Result<ScheduledTaskEnsured, Self::Error> {
        assert_eq!(entry.key, &test_key());
        if let Some(token) = self
            .cancel_during_ensure
            .lock()
            .expect("ensure hook should lock")
            .take()
        {
            token.cancel();
        }
        Ok(ScheduledTaskEnsured::Present)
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
    ) -> Result<FencedWrite, Self::Error> {
        assert_eq!(renewal.claim.key.name().as_str(), "cleanup");
        assert!(!renewal.claim_ttl.is_zero());
        self.renewals.fetch_add(1, Ordering::SeqCst);
        self.renewed_at
            .lock()
            .expect("renewal times should lock")
            .push(tokio::time::Instant::now());
        let delay = self
            .renewal_delay
            .lock()
            .expect("renewal delay should lock")
            .pop_front();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let scripted = self
            .renewal_script
            .lock()
            .expect("renewal script should lock")
            .pop_front();
        scripted.unwrap_or(Ok(FencedWrite::Applied))
    }

    async fn release_scheduled_task_claim(
        &self,
        claim: &ScheduledTaskClaim,
    ) -> Result<FencedWrite, Self::Error> {
        self.released_claims
            .lock()
            .expect("released claims should lock")
            .push(claim.clone());
        Ok(FencedWrite::Applied)
    }

    async fn complete_scheduled_task(
        &self,
        completion: ScheduledTaskCompletion,
    ) -> Result<FencedWrite, Self::Error> {
        self.completed
            .lock()
            .expect("completions should lock")
            .push(completion);
        Ok(FencedWrite::Applied)
    }
}

fn memory_store() -> MemoryScheduleStore {
    MemoryScheduleStore {
        calls: Arc::new(AtomicUsize::new(0)),
        renewals: Arc::new(AtomicUsize::new(0)),
        renewed_at: Arc::new(Mutex::new(Vec::new())),
        renewal_delay: Arc::new(Mutex::new(std::collections::VecDeque::new())),
        renewal_script: Arc::new(Mutex::new(std::collections::VecDeque::new())),
        cancel_during_claim: Arc::new(Mutex::new(None)),
        cancel_during_ensure: Arc::new(Mutex::new(None)),
        released_claims: Arc::new(Mutex::new(Vec::new())),
        completed: Arc::new(Mutex::new(Vec::new())),
        clock: test_clock(),
    }
}

/// The runner of `key`'s task over `store`, every minute, with `run` as its body.
fn task<Run>(
    store: MemoryScheduleStore,
    shutdown: &CancellationToken,
    claim_ttl: Duration,
    run: Run,
) -> ScheduledPeriodicTask<MemoryScheduleStore, fn() -> Duration, Run> {
    ScheduledPeriodicTask {
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl,
        interval: || TEST_INTERVAL,
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        store,
        run,
    }
}

/// A body that counts its runs, cancels `shutdown` and returns `outcome`.
fn counted(
    ran: &Arc<AtomicUsize>,
    shutdown: &CancellationToken,
    outcome: ScheduledRunOutcome,
) -> impl Fn() -> futures::future::Ready<ScheduledRunOutcome> + Send + Sync + 'static {
    let (ran, shutdown) = (Arc::clone(ran), shutdown.clone());
    move || {
        ran.fetch_add(1, Ordering::SeqCst);
        shutdown.cancel();
        futures::future::ready(outcome.clone())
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

    run_scheduled_periodic_task(task(
        store,
        &shutdown,
        Duration::from_secs(30),
        counted(&ran, &CancellationToken::new(), ScheduledRunOutcome::Idle),
    ))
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
    let ran = Arc::new(AtomicUsize::new(0));

    run_scheduled_periodic_task(task(
        store.clone(),
        &shutdown,
        Duration::from_secs(30),
        counted(&ran, &CancellationToken::new(), ScheduledRunOutcome::Idle),
    ))
    .await;

    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "no new work after cancellation"
    );
    assert_eq!(store.renewals.load(Ordering::SeqCst), 0);
    assert!(
        store.completed().is_empty(),
        "the firing is not completed, so next_run_at does not advance"
    );
    let released = store
        .released_claims
        .lock()
        .expect("released claims should lock");
    assert_eq!(released.len(), 1, "the unstarted claim is released");
    assert_eq!(released[0].owner_id, owner("runtime-a"));
}

/// A run completes its claim with the body's outcome, its finish as the store's clock reads it,
/// a start no later than the finish, and the interval.
#[tokio::test]
async fn a_due_run_completes_its_claim_with_its_outcome() {
    let shutdown = CancellationToken::new();
    let ran = Arc::new(AtomicUsize::new(0));
    let store = memory_store();
    let worked = ScheduledRunOutcome::Worked {
        summary: "removed 3 rows".to_owned(),
    };

    run_scheduled_periodic_task(task(
        store.clone(),
        &shutdown,
        Duration::from_secs(30),
        counted(&ran, &shutdown, worked.clone()),
    ))
    .await;

    assert_eq!(ran.load(Ordering::SeqCst), 1);
    let completed = store.completed();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].claim.key, test_key());
    assert_eq!(completed[0].outcome, worked);
    assert_eq!(completed[0].finished_at, test_start());
    // The start is the finish less the run's duration, measured with `Instant`.
    let ran_for = completed[0].finished_at - completed[0].started_at;
    assert!(
        ran_for >= chrono::TimeDelta::zero() && ran_for < chrono::TimeDelta::seconds(5),
        "{ran_for}"
    );
    assert_eq!(completed[0].interval, TEST_INTERVAL);
}

/// The interval is read after each run, not when the task was registered: a value the
/// configuration changed while the body ran is the one the completion schedules with (#706).
#[tokio::test]
async fn the_interval_is_read_after_each_run() {
    let shutdown = CancellationToken::new();
    let store = memory_store();
    let minutes = Arc::new(AtomicU64::new(1));
    let (body_minutes, interval_minutes) = (Arc::clone(&minutes), Arc::clone(&minutes));
    let body_shutdown = shutdown.clone();

    run_scheduled_periodic_task(ScheduledPeriodicTask {
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: Duration::from_secs(30),
        interval: move || Duration::from_mins(interval_minutes.load(Ordering::SeqCst)),
        jitter_cap: None,
        shutdown_token: shutdown.clone(),
        store: store.clone(),
        run: move || {
            body_minutes.store(7, Ordering::SeqCst);
            body_shutdown.cancel();
            futures::future::ready(ScheduledRunOutcome::Idle)
        },
    })
    .await;

    let completed = store.completed();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].interval, Duration::from_mins(7));
}

/// The interval is clamped once, within a second and a year: a zero interval would claim the
/// firing again at once, and one past the storable range would fail every completion.
#[tokio::test]
async fn the_interval_is_clamped_to_a_second_and_a_year() {
    for (configured, scheduled) in [
        (Duration::ZERO, super::run::MIN_SCHEDULED_INTERVAL),
        (Duration::MAX, super::run::MAX_SCHEDULED_INTERVAL),
    ] {
        let shutdown = CancellationToken::new();
        let store = memory_store();
        let body_shutdown = shutdown.clone();
        run_scheduled_periodic_task(ScheduledPeriodicTask {
            key: test_key(),
            display_name: "Cleanup",
            owner_id: owner("runtime-a"),
            claim_ttl: Duration::from_secs(30),
            interval: move || configured,
            jitter_cap: None,
            shutdown_token: shutdown.clone(),
            store: store.clone(),
            run: move || {
                body_shutdown.cancel();
                futures::future::ready(ScheduledRunOutcome::Idle)
            },
        })
        .await;
        let completed = store.completed();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].interval, scheduled, "{configured:?}");
    }
    assert_eq!(super::run::MIN_SCHEDULED_INTERVAL, Duration::from_secs(1));
    assert_eq!(
        super::run::MAX_SCHEDULED_INTERVAL,
        Duration::from_hours(366 * 24)
    );
}

/// A finish the clock cannot read leaves the claim to expire: there is no time to date the run
/// with, so nothing is completed and the firing runs again after its claim (#404).
#[tokio::test]
async fn an_unreadable_finish_completes_nothing() {
    let shutdown = CancellationToken::new();
    let ran = Arc::new(AtomicUsize::new(0));
    let manual = aster_forge_utils::time::ManualClock::new(chrono::DateTime::<Utc>::UNIX_EPOCH);
    manual.advance(chrono::TimeDelta::seconds(-1));
    let store = MemoryScheduleStore {
        clock: aster_forge_db::clock::Clock::new(Arc::new(manual)),
        ..memory_store()
    };

    run_scheduled_periodic_task(task(
        store.clone(),
        &shutdown,
        Duration::from_secs(30),
        counted(&ran, &shutdown, ScheduledRunOutcome::Idle),
    ))
    .await;

    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert!(store.completed().is_empty(), "no finish, no completion");
}

/// A body that panics completes its claim as `Failed { code: "panic" }`, with Forge's own text:
/// the payload, which may hold anything the body formatted, is never stored.
#[tokio::test]
async fn a_panic_completes_the_claim_as_a_failure_without_its_payload() {
    let shutdown = CancellationToken::new();
    let store = memory_store();
    let body_shutdown = shutdown.clone();

    run_scheduled_periodic_task(task(
        store.clone(),
        &shutdown,
        Duration::from_secs(30),
        move || {
            body_shutdown.cancel();
            async {
                panic!("secret-payload");
                #[expect(
                    unreachable_code,
                    reason = "The test intentionally panics to exercise scheduled-task failure handling."
                )]
                ScheduledRunOutcome::Idle
            }
        },
    ))
    .await;

    let completed = store.completed();
    assert_eq!(completed.len(), 1);
    assert_eq!(
        completed[0].outcome,
        ScheduledRunOutcome::Failed {
            code: "panic",
            text: "the task panicked".to_owned(),
        }
    );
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

/// The documented boundary of the renewal schedule: renewal ticks fall at `TTL/3`, `2·TTL/3`
/// and `TTL`. With the first two renewals failing, the third falls exactly at the original
/// claim expiry (not before), where another runtime may reclaim the firing.
#[tokio::test(start_paused = true)]
async fn two_failed_renewals_place_the_third_tick_at_the_original_expiry() {
    let store = memory_store();
    {
        let mut script = store
            .renewal_script
            .lock()
            .expect("renewal script should lock");
        script.push_back(Err(std::io::Error::other("store unavailable")));
        script.push_back(Err(std::io::Error::other("store unavailable")));
        script.push_back(Ok(FencedWrite::Fenced));
    }
    let renewed_at = store.renewed_at.clone();
    let claim_ttl = std::time::Duration::from_secs(30);
    let started = tokio::time::Instant::now();
    run_scheduled_claim_renewal_loop(
        store,
        test_claim(),
        claim_ttl,
        scheduled_claim_renew_interval(claim_ttl),
        CancellationToken::new(),
    )
    .await;
    let times = renewed_at.lock().expect("renewal times").clone();
    let elapsed: Vec<std::time::Duration> =
        times.iter().map(|at| at.duration_since(started)).collect();
    assert_eq!(
        elapsed,
        [
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(20),
            claim_ttl,
        ],
        "ticks at TTL/3, 2TTL/3 and TTL"
    );
}

/// A renewal that outlasts its next tick shifts that tick later (`Delay` behavior): the first
/// renewal starts at TTL/3 (10 s) and runs for half a TTL, so the second starts at its finish
/// (25 s) instead of the scheduled 2·TTL/3 (20 s); it never catches up earlier.
#[tokio::test(start_paused = true)]
async fn a_delayed_renewal_shifts_the_next_tick_later() {
    let store = memory_store();
    {
        store
            .renewal_delay
            .lock()
            .expect("renewal delay should lock")
            .push_back(std::time::Duration::from_secs(15));
        let mut script = store
            .renewal_script
            .lock()
            .expect("renewal script should lock");
        script.push_back(Ok(FencedWrite::Applied));
        script.push_back(Ok(FencedWrite::Fenced));
    }
    let renewed_at = store.renewed_at.clone();
    let claim_ttl = std::time::Duration::from_secs(30);
    let started = tokio::time::Instant::now();
    run_scheduled_claim_renewal_loop(
        store,
        test_claim(),
        claim_ttl,
        scheduled_claim_renew_interval(claim_ttl),
        CancellationToken::new(),
    )
    .await;
    let times = renewed_at.lock().expect("renewal times").clone();
    let elapsed: Vec<std::time::Duration> =
        times.iter().map(|at| at.duration_since(started)).collect();
    assert_eq!(
        elapsed,
        [
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(25),
        ],
        "the second tick shifts to the first renewal's finish, not the scheduled 20s"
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
        .push_back(Ok(FencedWrite::Fenced));
    let renewals = store.renewals.clone();

    // `Fenced` means the ownership predicate no longer matches: the loop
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
    let renewals_for_task = renewals.clone();
    let body_shutdown = shutdown.clone();

    run_scheduled_periodic_task(task(
        store.clone(),
        &shutdown,
        // 30ms TTL derives a 10ms renewal interval, so a body that waits for
        // two renewals provably outlives the original claim window.
        Duration::from_millis(30),
        move || {
            let (renewals, shutdown) = (renewals_for_task.clone(), body_shutdown.clone());
            async move {
                tokio::time::timeout(Duration::from_secs(5), async move {
                    while renewals.load(Ordering::SeqCst) < 2 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("claim should be renewed while the task body runs");
                shutdown.cancel();
                ScheduledRunOutcome::Idle
            }
        },
    ))
    .await;

    assert_eq!(store.completed().len(), 1);
    let renewed = renewals.load(Ordering::SeqCst);
    assert!(renewed >= 2);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        renewals.load(Ordering::SeqCst),
        renewed,
        "renewal loop must stop before the claim is completed"
    );
}

/// A body still working when its runtime is cancelled (a shutdown, a lost lease) stops at its
/// next await: an upkeep draining a backlog finishes no call after the cancellation, the firing
/// is released rather than completed, and the claim's renewal stops. The clock is paused; each
/// call takes a second of it.
#[cfg(feature = "runtime")]
#[tokio::test(start_paused = true)]
async fn a_body_stops_with_its_runtime_within_one_call() {
    let shutdown = CancellationToken::new();
    let store = memory_store();
    let calls = Arc::new(AtomicUsize::new(0));
    let (body_calls, body_shutdown) = (Arc::clone(&calls), shutdown.clone());

    run_scheduled_periodic_task(task(
        store.clone(),
        &shutdown,
        Duration::from_secs(30),
        move || {
            let (calls, shutdown) = (Arc::clone(&body_calls), body_shutdown.clone());
            async move {
                let mut steps = crate::UpkeepSteps::default();
                steps
                    .drain("audit log rows", "audit", |limit| {
                        let (calls, shutdown) = (Arc::clone(&calls), shutdown.clone());
                        async move {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            // The third call commits, then the runtime is cancelled.
                            if calls.fetch_add(1, Ordering::SeqCst) == 2 {
                                shutdown.cancel();
                            }
                            Ok::<_, std::io::Error>(u64::from(limit.get()))
                        }
                    })
                    .await;
                steps.outcome()
            }
        },
    ))
    .await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "no call finishes after the cancellation"
    );
    assert!(
        store.completed().is_empty(),
        "the stopped run is not recorded"
    );
    assert_eq!(
        store
            .released_claims
            .lock()
            .expect("released claims should lock")
            .len(),
        1,
        "its firing is given back"
    );
}
