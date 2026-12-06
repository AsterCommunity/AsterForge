use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::{
    ClaimableTaskRecord, DispatchStats, TaskClaimStore, TaskDispatchOutcome, TaskLaneConfig,
    available_lane_capacity, claim_due_for_lane, claim_limit_to_u64, dispatch_lanes,
    drain_dispatcher, run_claimed_task_batch, run_with_concurrency_limit,
};
use crate::TaskRecord;
use aster_forge_utils::time::ManualClock;
use chrono::{DateTime, TimeDelta, Utc};

/// The time every test claim is requested at.
fn test_start() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time")
}

fn test_clock() -> ManualClock {
    ManualClock::new(test_start())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestLane {
    Default,
}

impl crate::DispatchLane for TestLane {
    fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestKind {
    Example,
}

impl std::fmt::Display for TestKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Example => formatter.write_str("example"),
        }
    }
}

#[derive(Debug, Clone)]
struct TestTask {
    id: i64,
    kind: TestKind,
    processing_token: i64,
}

impl TaskRecord<TestKind> for TestTask {
    fn id(&self) -> i64 {
        self.id
    }

    fn kind(&self) -> TestKind {
        self.kind
    }

    fn payload_json(&self) -> &'static str {
        "{}"
    }

    fn result_json(&self) -> Option<&str> {
        None
    }
}

impl ClaimableTaskRecord<TestKind> for TestTask {
    fn processing_token(&self) -> i64 {
        self.processing_token
    }
}

struct TestClaimStore {
    due: Vec<TestTask>,
    active: u64,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl TaskClaimStore<TestTask, TestKind, TestLane> for TestClaimStore {
    type Error = crate::TaskCoreError;
    async fn claim(
        &self,
        request: super::TaskClaimRequest<TestKind, TestLane>,
    ) -> crate::Result<Vec<(TestTask, crate::TaskLease)>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // Timed by the injected clock, with a 60-second processing window.
        assert_eq!(request.now, test_start());
        assert_eq!(request.stale_before, test_start() - TimeDelta::seconds(60));
        let available = request
            .lane
            .cluster_limit
            .map_or(request.max_claim, |limit| {
                available_lane_capacity(limit, self.active).min(request.max_claim)
            });
        self.due
            .iter()
            .take(available)
            .map(|task| {
                Ok((
                    task.clone(),
                    crate::TaskLease::new(
                        task.id,
                        task.processing_token.checked_add(1).ok_or(
                            crate::TaskCoreError::ProcessingTokenOverflow { task_id: task.id },
                        )?,
                    ),
                ))
            })
            .collect()
    }
}

const TEST_KINDS: &[TestKind] = &[TestKind::Example];

#[test]
fn available_lane_capacity_saturates_at_zero() {
    assert_eq!(available_lane_capacity(4, 0), 4);
    assert_eq!(available_lane_capacity(4, 2), 2);
    assert_eq!(available_lane_capacity(4, 4), 0);
    assert_eq!(available_lane_capacity(4, 9), 0);
    assert_eq!(available_lane_capacity(4, u64::MAX), 0);
}

#[test]
fn claim_limit_to_u64_accepts_common_limits() {
    assert_eq!(claim_limit_to_u64(0), 0);
    assert_eq!(claim_limit_to_u64(16), 16);
}

#[tokio::test]
async fn claim_due_for_lane_returns_claimed_tasks_with_leases() {
    let store = TestClaimStore {
        due: vec![TestTask {
            id: 42,
            kind: TestKind::Example,
            processing_token: 7,
        }],
        active: 0,
        calls: AtomicUsize::new(0),
    };
    let lane_config = TaskLaneConfig {
        lane: TestLane::Default,
        kinds: TEST_KINDS,
        limit: 2,
        cluster_limit: Some(2),
    };

    let claimed = claim_due_for_lane(
        &store,
        lane_config,
        2,
        60,
        |_| TestLane::Default,
        &test_clock(),
    )
    .await
    .expect("claim should succeed");

    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].0.id, 42);
    assert_eq!(claimed[0].1.task_id, 42);
    assert_eq!(claimed[0].1.processing_token, 8);
}

#[tokio::test]
async fn claim_due_for_lane_skips_when_lane_is_at_capacity() {
    let store = TestClaimStore {
        due: vec![TestTask {
            id: 42,
            kind: TestKind::Example,
            processing_token: 7,
        }],
        active: 2,
        calls: AtomicUsize::new(0),
    };
    let lane_config = TaskLaneConfig {
        lane: TestLane::Default,
        kinds: TEST_KINDS,
        limit: 2,
        cluster_limit: Some(2),
    };

    let claimed = claim_due_for_lane(
        &store,
        lane_config,
        2,
        60,
        |_| TestLane::Default,
        &test_clock(),
    )
    .await
    .expect("claim should succeed");

    assert!(claimed.is_empty());
}

#[test]
fn dispatch_stats_tracks_activity_and_adds_outcomes() {
    let mut stats = DispatchStats::default();
    assert!(!stats.has_activity());

    stats.claimed = 2;
    assert!(stats.has_activity());

    stats.add_outcome(TaskDispatchOutcome {
        canceled: 0,
        succeeded: 1,
        retried: 2,
        failed: 3,
    });
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.retried, 2);
    assert_eq!(stats.failed, 3);

    stats.add(DispatchStats {
        canceled: 0,
        claimed: 4,
        succeeded: 5,
        retried: 6,
        failed: 7,
    });
    assert_eq!(stats.claimed, 6);
    assert_eq!(stats.succeeded, 6);
    assert_eq!(stats.retried, 8);
    assert_eq!(stats.failed, 10);
}

#[tokio::test]
async fn run_with_concurrency_limit_caps_parallelism() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));

    let mut results = run_with_concurrency_limit(vec![1, 2, 3, 4, 5], 2, {
        let active = active.clone();
        let peak = peak.clone();
        move |value| {
            let active = active.clone();
            let peak = peak.clone();
            async move {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(1)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                value * 2
            }
        }
    })
    .await;
    results.sort_unstable();

    assert_eq!(results, vec![2, 4, 6, 8, 10]);
    assert_eq!(peak.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn dispatch_lanes_aggregates_successful_lane_stats() {
    let lanes = vec![
        TaskLaneConfig {
            lane: TestLane::Default,
            kinds: TEST_KINDS,
            limit: 1,
            cluster_limit: Some(2),
        },
        TaskLaneConfig {
            lane: TestLane::Default,
            kinds: TEST_KINDS,
            limit: 2,
            cluster_limit: Some(2),
        },
    ];

    let stats = dispatch_lanes(lanes, 2, |lane| async move {
        Ok::<_, ()>(DispatchStats {
            canceled: 0,
            claimed: lane.limit,
            succeeded: lane.limit,
            retried: 0,
            failed: 0,
        })
    })
    .await
    .expect("lane dispatch should succeed");

    assert_eq!(stats.claimed, 3);
    assert_eq!(stats.succeeded, 3);
}

#[tokio::test]
async fn dispatch_lanes_returns_first_error_after_all_lanes_finish() {
    let lanes = vec![
        TaskLaneConfig {
            lane: TestLane::Default,
            kinds: TEST_KINDS,
            limit: 1,
            cluster_limit: Some(2),
        },
        TaskLaneConfig {
            lane: TestLane::Default,
            kinds: TEST_KINDS,
            limit: 2,
            cluster_limit: Some(2),
        },
    ];
    let calls = Arc::new(AtomicUsize::new(0));

    let error = dispatch_lanes(lanes, 2, {
        let calls = calls.clone();
        move |lane| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if lane.limit == 1 {
                    Err("first")
                } else {
                    Ok(DispatchStats::default())
                }
            }
        }
    })
    .await
    .expect_err("lane dispatch should return first error");

    assert_eq!(error, "first");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn run_claimed_task_batch_sorts_and_aggregates_outcomes() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));

    let stats = run_claimed_task_batch(
        vec![
            (2, TaskDispatchOutcome::retried()),
            (1, TaskDispatchOutcome::succeeded()),
        ],
        |(order, _)| *order,
        {
            let seen = seen.clone();
            move |(order, outcome)| {
                let seen = seen.clone();
                async move {
                    match seen.lock() {
                        Ok(mut seen) => seen.push(order),
                        Err(poisoned) => poisoned.into_inner().push(order),
                    }
                    Ok::<_, ()>(outcome)
                }
            }
        },
    )
    .await
    .expect("claimed task batch should succeed");

    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.retried, 1);
    let seen = match seen.lock() {
        Ok(seen) => seen.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    assert_eq!(seen, vec![1, 2]);
}

#[tokio::test]
async fn drain_dispatcher_accumulates_until_queue_and_processing_are_empty() {
    let dispatch_calls = Arc::new(AtomicUsize::new(0));
    let count_calls = Arc::new(AtomicUsize::new(0));

    let stats = drain_dispatcher(
        4,
        Duration::from_millis(1),
        {
            let dispatch_calls = dispatch_calls.clone();
            move || {
                let dispatch_calls = dispatch_calls.clone();
                async move {
                    let call = dispatch_calls.fetch_add(1, Ordering::SeqCst);
                    let stats = match call {
                        0 => DispatchStats {
                            canceled: 0,
                            claimed: 2,
                            succeeded: 1,
                            retried: 0,
                            failed: 0,
                        },
                        _ => DispatchStats::default(),
                    };
                    Ok::<_, ()>(stats)
                }
            }
        },
        {
            let count_calls = count_calls.clone();
            move || {
                let count_calls = count_calls.clone();
                async move {
                    count_calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, ()>(0)
                }
            }
        },
    )
    .await
    .expect("drain should succeed");

    assert_eq!(stats.claimed, 2);
    assert_eq!(stats.succeeded, 1);
    assert_eq!(dispatch_calls.load(Ordering::SeqCst), 2);
    assert_eq!(count_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn drain_dispatcher_stops_at_max_rounds_when_processing_stays_active() {
    let dispatch_calls = Arc::new(AtomicUsize::new(0));
    let count_calls = Arc::new(AtomicUsize::new(0));

    let stats = drain_dispatcher(
        3,
        Duration::from_millis(1),
        {
            let dispatch_calls = dispatch_calls.clone();
            move || {
                let dispatch_calls = dispatch_calls.clone();
                async move {
                    dispatch_calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, ()>(DispatchStats::default())
                }
            }
        },
        {
            let count_calls = count_calls.clone();
            move || {
                let count_calls = count_calls.clone();
                async move {
                    count_calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, ()>(1)
                }
            }
        },
    )
    .await
    .expect("drain should succeed");

    assert_eq!(stats, DispatchStats::default());
    assert_eq!(dispatch_calls.load(Ordering::SeqCst), 3);
    assert_eq!(count_calls.load(Ordering::SeqCst), 3);
}
#[tokio::test]
async fn invalid_store_results_are_rejected_without_panicking() {
    struct InvalidStore {
        id: i64,
        token: i64,
        count: usize,
    }
    #[async_trait::async_trait]
    impl TaskClaimStore<TestTask, TestKind, TestLane> for InvalidStore {
        type Error = crate::TaskCoreError;
        async fn claim(
            &self,
            _: super::TaskClaimRequest<TestKind, TestLane>,
        ) -> crate::Result<Vec<(TestTask, crate::TaskLease)>> {
            Ok((0..self.count)
                .map(|_| {
                    (
                        TestTask {
                            id: 42,
                            kind: TestKind::Example,
                            processing_token: 7,
                        },
                        crate::TaskLease::new(self.id, self.token),
                    )
                })
                .collect())
        }
    }
    let lane = TaskLaneConfig {
        lane: TestLane::Default,
        kinds: TEST_KINDS,
        limit: 2,
        cluster_limit: None,
    };
    for store in [
        InvalidStore {
            id: 999,
            token: 8,
            count: 1,
        },
        InvalidStore {
            id: 42,
            token: 7,
            count: 1,
        },
        InvalidStore {
            id: 42,
            token: 8,
            count: 2,
        },
        InvalidStore {
            id: 42,
            token: 8,
            count: 3,
        },
    ] {
        assert!(
            claim_due_for_lane(&store, lane, 2, 60, |_| TestLane::Default, &test_clock())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn no_available_local_slots_never_calls_the_store() {
    let store = TestClaimStore {
        due: vec![],
        active: 0,
        calls: AtomicUsize::new(0),
    };
    for (limit, slots) in [(2, 0), (0, 2)] {
        let lane = TaskLaneConfig {
            lane: TestLane::Default,
            kinds: TEST_KINDS,
            limit,
            cluster_limit: None,
        };
        assert!(
            claim_due_for_lane(
                &store,
                lane,
                slots,
                60,
                |_| TestLane::Default,
                &test_clock()
            )
            .await
            .unwrap()
            .is_empty()
        );
    }
    assert_eq!(store.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn store_token_overflow_propagates_without_an_invalid_lease() {
    let store = TestClaimStore {
        due: vec![TestTask {
            id: 42,
            kind: TestKind::Example,
            processing_token: i64::MAX,
        }],
        active: 0,
        calls: AtomicUsize::new(0),
    };
    let lane = TaskLaneConfig {
        lane: TestLane::Default,
        kinds: TEST_KINDS,
        limit: 1,
        cluster_limit: None,
    };
    let error = claim_due_for_lane(&store, lane, 1, 60, |_| TestLane::Default, &test_clock())
        .await
        .unwrap_err();
    assert_eq!(store.calls.load(Ordering::SeqCst), 1);
    assert!(
        matches!(error, crate::TaskCoreError::ProcessingTokenOverflow { .. }),
        "{error:?}"
    );
}

#[test]
fn request_timing_saturates_and_token_overflow_is_checked() {
    let now = test_start();
    let request = super::TaskClaimRequest {
        lane: TaskLaneConfig {
            lane: TestLane::Default,
            kinds: TEST_KINDS,
            limit: 1,
            cluster_limit: None,
        },
        max_claim: 1,
        now,
        stale_before: now,
        lease_expires_at: now,
        processing_stale_secs: i64::MAX,
    }
    .at(now);
    assert_eq!(
        request.stale_before,
        chrono::DateTime::<chrono::Utc>::MIN_UTC
    );
    assert_eq!(
        request.lease_expires_at,
        chrono::DateTime::<chrono::Utc>::MAX_UTC
    );
    assert!(
        super::task_claim_candidates(&[TestTask {
            id: 1,
            kind: TestKind::Example,
            processing_token: i64::MAX
        }])
        .is_err()
    );
}

/// A claim failure `claim_due_for_lane` returns is logged at DEBUG only: the caller reports it
/// (#294 P1), so nothing here is a WARN or an ERROR.
#[tokio::test]
async fn returned_claim_failures_log_at_debug_only() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    struct FailingStore;
    #[async_trait::async_trait]
    impl TaskClaimStore<TestTask, TestKind, TestLane> for FailingStore {
        type Error = crate::TaskCoreError;
        async fn claim(
            &self,
            _: super::TaskClaimRequest<TestKind, TestLane>,
        ) -> crate::Result<Vec<(TestTask, crate::TaskLease)>> {
            Err(crate::TaskCoreError::ProcessingTokenOverflow { task_id: 7 })
        }
    }
    struct MismatchedLeaseStore;
    #[async_trait::async_trait]
    impl TaskClaimStore<TestTask, TestKind, TestLane> for MismatchedLeaseStore {
        type Error = crate::TaskCoreError;
        async fn claim(
            &self,
            _: super::TaskClaimRequest<TestKind, TestLane>,
        ) -> crate::Result<Vec<(TestTask, crate::TaskLease)>> {
            let task = TestTask {
                id: 42,
                kind: TestKind::Example,
                processing_token: 7,
            };
            Ok(vec![(task, crate::TaskLease::new(999, 8))])
        }
    }
    let lane = TaskLaneConfig {
        lane: TestLane::Default,
        kinds: TEST_KINDS,
        limit: 2,
        cluster_limit: None,
    };

    let logs = CapturedLogs::new();
    let (failed, rejected) = logs
        .capture_future(async {
            (
                claim_due_for_lane(
                    &FailingStore,
                    lane,
                    2,
                    60,
                    |_| TestLane::Default,
                    &test_clock(),
                )
                .await,
                claim_due_for_lane(
                    &MismatchedLeaseStore,
                    lane,
                    2,
                    60,
                    |_| TestLane::Default,
                    &test_clock(),
                )
                .await,
            )
        })
        .await;
    assert!(failed.is_err());
    assert!(matches!(
        rejected,
        Err(crate::TaskCoreError::InvalidClaim { task_id: 42 })
    ));

    let events = logs.events();
    assert!(
        events
            .iter()
            .all(|event| matches!(event.level, Level::Debug | Level::Trace)),
        "{}",
        logs.text()
    );
    let store_failed = events
        .iter()
        .find(|event| event.message == "lane claim store failed")
        .expect("the store failure is logged");
    assert_eq!(store_failed.field("error_kind"), Some("claim_store_error"));
    assert_eq!(store_failed.spans[0].name, "lane_claim");
    assert!(
        store_failed.spans[0]
            .fields
            .contains(&("lane", "default".to_owned())),
        "{:?}",
        store_failed.spans
    );
    let contract = events
        .iter()
        .find(|event| event.message == "lane claim contract rejected")
        .expect("the rejection is logged");
    assert_eq!(contract.level, Level::Debug);
    assert_eq!(contract.field("task_id"), Some("42"));
}
