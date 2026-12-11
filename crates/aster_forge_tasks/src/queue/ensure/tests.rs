#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    id: i64,
    target: &'static str,
    state: TaskLifecycleState,
    dedupe_key: Option<&'static str>,
}

impl LifecycleTaskRecord for Row {
    fn lifecycle_state(&self) -> TaskLifecycleState {
        self.state
    }
}

impl crate::TaskRecord<&'static str> for Row {
    fn id(&self) -> i64 {
        self.id
    }

    fn kind(&self) -> &'static str {
        "thumbnail"
    }

    fn payload_json(&self) -> &'static str {
        "{}"
    }

    fn result_json(&self) -> Option<&str> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreError {
    Lookup,
    Insert,
}

/// In-memory task table with a unique dedupe-key column, like a product `background_tasks`.
#[derive(Default)]
struct Store {
    rows: Mutex<Vec<Row>>,
    events: Mutex<Vec<&'static str>>,
    wakes: AtomicUsize,
}

impl Store {
    fn with(rows: Vec<Row>) -> Self {
        Self {
            rows: Mutex::new(rows),
            ..Self::default()
        }
    }

    fn row(id: i64, state: TaskLifecycleState) -> Row {
        Row {
            id,
            target: "thumb:1",
            state,
            dedupe_key: None,
        }
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "mirrors a fallible product repository; failures are injected through closures"
    )]
    fn find_latest(&self, target: &str) -> Result<Option<Row>, StoreError> {
        self.events.lock().unwrap().push("find");
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|row| row.target == target)
            .max_by_key(|row| row.id)
            .cloned())
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "mirrors a fallible product repository; failures are injected through closures"
    )]
    fn insert(
        &self,
        target: &'static str,
        dedupe_key: Option<&'static str>,
    ) -> Result<TaskEnqueueOutcome<Row>, StoreError> {
        self.events.lock().unwrap().push("enqueue");
        let mut rows = self.rows.lock().unwrap();
        if let Some(key) = dedupe_key
            && let Some(holder) = rows.iter().find(|row| row.dedupe_key == Some(key))
        {
            return Ok(TaskEnqueueOutcome::Deduplicated(holder.clone()));
        }
        let row = Row {
            id: rows.iter().map(|row| row.id).max().unwrap_or(0) + 1,
            target,
            state: TaskLifecycleState::Pending,
            dedupe_key,
        };
        rows.push(row.clone());
        Ok(TaskEnqueueOutcome::Inserted(row))
    }

    fn wake(&self) {
        self.events.lock().unwrap().push("wake");
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }

    fn set_state(&self, id: i64, state: TaskLifecycleState) {
        let mut rows = self.rows.lock().unwrap();
        rows.iter_mut().find(|row| row.id == id).unwrap().state = state;
    }

    fn len(&self) -> usize {
        self.rows.lock().unwrap().len()
    }

    fn wakes(&self) -> usize {
        self.wakes.load(Ordering::SeqCst)
    }

    fn take_events(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    async fn ensure(
        &self,
        dedupe_key: Option<&'static str>,
    ) -> Result<EnsuredTask<Row>, StoreError> {
        ensure_active_task(
            || async { self.find_latest("thumb:1") },
            || async { self.insert("thumb:1", dedupe_key) },
            || self.wake(),
        )
        .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expected {
    Enqueued,
    AlreadyActive,
    PreviouslyFailed,
}

fn kind(outcome: &EnsuredTask<Row>) -> &'static str {
    match outcome {
        EnsuredTask::Enqueued(_) => "enqueued",
        EnsuredTask::AlreadyActive(_) => "already_active",
        EnsuredTask::PreviouslyFailed(_) => "previously_failed",
        EnsuredTask::DedupeKeyHeld(_) => "dedupe_key_held",
    }
}

#[tokio::test]
async fn every_latest_state_dispatches_per_the_frozen_contract() {
    use TaskLifecycleState::{Canceled, Canceling, Failed, Pending, Processing, Retry, Succeeded};
    let matrix = [
        (None, Expected::Enqueued),
        (Some(Pending), Expected::AlreadyActive),
        (Some(Processing), Expected::AlreadyActive),
        (Some(Canceling), Expected::AlreadyActive),
        (Some(Retry), Expected::AlreadyActive),
        (Some(Succeeded), Expected::Enqueued),
        (Some(Failed), Expected::PreviouslyFailed),
        (Some(Canceled), Expected::Enqueued),
    ];
    // The matrix covers every state exactly once.
    let covered = matrix
        .iter()
        .filter_map(|(state, _)| *state)
        .collect::<Vec<_>>();
    assert_eq!(covered, TaskLifecycleState::ALL);

    for (state, expected) in matrix {
        let store = Store::with(
            state
                .map(|state| Store::row(7, state))
                .into_iter()
                .collect(),
        );
        let outcome = store.ensure(None).await.unwrap();
        let events = store.take_events();
        match expected {
            Expected::Enqueued => {
                assert_eq!(kind(&outcome), "enqueued", "{state:?}");
                assert_eq!(
                    outcome.task().id,
                    if state.is_some() { 8 } else { 1 },
                    "{state:?}"
                );
                assert_eq!(outcome.task().state, Pending);
                assert_eq!(events, ["find", "enqueue", "wake"], "{state:?}");
                assert_eq!(store.len(), usize::from(state.is_some()) + 1);
            }
            Expected::AlreadyActive => {
                assert_eq!(
                    outcome,
                    EnsuredTask::AlreadyActive(Store::row(7, state.unwrap()))
                );
                assert_eq!(events, ["find", "wake"], "{state:?}");
                assert_eq!(store.len(), 1);
            }
            Expected::PreviouslyFailed => {
                assert_eq!(
                    outcome,
                    EnsuredTask::PreviouslyFailed(Store::row(7, Failed))
                );
                assert_eq!(events, ["find"], "{state:?}");
                assert_eq!(store.len(), 1);
            }
        }
        assert_eq!(
            store.wakes(),
            usize::from(expected != Expected::PreviouslyFailed),
            "{state:?}"
        );
    }
}

#[test]
fn active_classification_matches_the_contract_table() {
    let active = TaskLifecycleState::ALL
        .into_iter()
        .filter(|state| state.is_active())
        .collect::<Vec<_>>();
    assert_eq!(
        active,
        [
            TaskLifecycleState::Pending,
            TaskLifecycleState::Processing,
            TaskLifecycleState::Canceling,
            TaskLifecycleState::Retry,
        ]
    );
    let unique = TaskLifecycleState::ALL
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(unique.len(), TaskLifecycleState::ALL.len());
}

#[tokio::test]
async fn only_the_latest_task_for_the_target_decides() {
    // An old failure does not block a target whose newest task succeeded.
    let store = Store::with(vec![
        Store::row(1, TaskLifecycleState::Failed),
        Store::row(2, TaskLifecycleState::Succeeded),
        Row {
            target: "thumb:other",
            ..Store::row(3, TaskLifecycleState::Processing)
        },
    ]);
    let outcome = store.ensure(None).await.unwrap();
    assert_eq!(kind(&outcome), "enqueued");
    assert_eq!(outcome.into_task().id, 4);

    // An old success does not hide a newer failure.
    let store = Store::with(vec![
        Store::row(1, TaskLifecycleState::Succeeded),
        Store::row(2, TaskLifecycleState::Failed),
    ]);
    assert_eq!(
        kind(&store.ensure(None).await.unwrap()),
        "previously_failed"
    );
    assert_eq!(store.len(), 2);
}

#[tokio::test]
async fn repeated_requests_converge_on_one_task() {
    let store = Store::default();
    assert_eq!(kind(&store.ensure(None).await.unwrap()), "enqueued");
    for _ in 0..3 {
        assert_eq!(kind(&store.ensure(None).await.unwrap()), "already_active");
    }
    assert_eq!(store.len(), 1);
    assert_eq!(store.wakes(), 4);
}

#[tokio::test]
async fn operator_retry_of_a_failed_task_restores_the_active_path() {
    let store = Store::with(vec![Store::row(1, TaskLifecycleState::Failed)]);
    assert_eq!(
        kind(&store.ensure(None).await.unwrap()),
        "previously_failed"
    );
    assert_eq!(
        kind(&store.ensure(None).await.unwrap()),
        "previously_failed"
    );
    assert_eq!(store.wakes(), 0);

    // An operator retries the same row; requests now just wake consumers for it.
    for retried in [TaskLifecycleState::Retry, TaskLifecycleState::Pending] {
        store.set_state(1, retried);
        assert_eq!(
            store.ensure(None).await.unwrap(),
            EnsuredTask::AlreadyActive(Store::row(1, retried))
        );
    }
    assert_eq!(store.len(), 1);
    assert_eq!(store.wakes(), 2);

    // Once the retried task succeeds, a later request (artifact evicted) rebuilds.
    store.set_state(1, TaskLifecycleState::Succeeded);
    assert_eq!(kind(&store.ensure(None).await.unwrap()), "enqueued");
    assert_eq!(store.len(), 2);

    // If the retry fails again, requests stop rebuilding again.
    store.set_state(2, TaskLifecycleState::Failed);
    assert_eq!(
        kind(&store.ensure(None).await.unwrap()),
        "previously_failed"
    );
    assert_eq!(store.len(), 2);
}

/// Two first requests both observe "no task" before either inserts.
async fn race(store: &Store, dedupe_key: Option<&'static str>) -> [EnsuredTask<Row>; 2] {
    let barrier = tokio::sync::Barrier::new(2);
    let ensure = || {
        ensure_active_task(
            || async {
                let latest = store.find_latest("thumb:1");
                barrier.wait().await;
                latest
            },
            || async { store.insert("thumb:1", dedupe_key) },
            || store.wake(),
        )
    };
    let (first, second) = tokio::join!(ensure(), ensure());
    [first.unwrap(), second.unwrap()]
}

#[tokio::test]
async fn dedupe_key_resolves_a_first_request_race_to_one_enqueued_and_one_active() {
    let store = Store::default();
    let outcomes = race(&store, Some("thumbnail:blob:1")).await;
    let mut kinds = outcomes.iter().map(kind).collect::<Vec<_>>();
    kinds.sort_unstable();
    assert_eq!(kinds, ["already_active", "enqueued"]);
    assert_eq!(store.len(), 1);
    // Both outcomes refer to the single row that holds the key.
    assert_eq!(outcomes[0].task(), outcomes[1].task());
    // Both callers wake consumers: one for its insert, one for the active winner.
    assert_eq!(store.wakes(), 2);
}

#[tokio::test]
async fn without_a_dedupe_key_a_first_request_race_enqueues_twice() {
    let store = Store::default();
    let outcomes = race(&store, None).await;
    assert!(outcomes.iter().all(|outcome| kind(outcome) == "enqueued"));
    assert_eq!(store.len(), 2);
    assert_eq!(store.wakes(), 2);
}

#[tokio::test]
async fn dedupe_collision_is_classified_by_the_row_holding_the_key() {
    use TaskLifecycleState::{Canceled, Canceling, Failed, Pending, Processing, Retry, Succeeded};
    for holder_state in TaskLifecycleState::ALL {
        // The latest lookup sees a rebuildable row, but the key is held by another row whose
        // state the race (or a missing key release) left behind.
        let holder = Row {
            dedupe_key: Some("key"),
            ..Store::row(1, holder_state)
        };
        let store = Store::with(vec![holder.clone()]);
        let outcome = ensure_active_task(
            || async { Ok::<_, StoreError>(None::<Row>) },
            || async { store.insert("thumb:1", Some("key")) },
            || store.wake(),
        )
        .await
        .unwrap();
        let (expected, wakes) = match holder_state {
            Pending | Processing | Canceling | Retry => (EnsuredTask::AlreadyActive(holder), 1),
            Failed => (EnsuredTask::PreviouslyFailed(holder), 0),
            Succeeded | Canceled => (EnsuredTask::DedupeKeyHeld(holder), 0),
        };
        assert_eq!(outcome, expected, "{holder_state:?}");
        assert_eq!(store.wakes(), wakes, "{holder_state:?}");
        assert_eq!(store.len(), 1, "a held key never produces a second row");
    }
}

#[tokio::test]
async fn terminal_row_holding_its_key_blocks_rebuild_visibly() {
    // The product forgot to release the key when the task succeeded.
    let store = Store::with(vec![Row {
        dedupe_key: Some("thumbnail:blob:1"),
        ..Store::row(1, TaskLifecycleState::Succeeded)
    }]);
    let outcome = store.ensure(Some("thumbnail:blob:1")).await.unwrap();
    assert_eq!(kind(&outcome), "dedupe_key_held");
    assert_eq!(outcome.task().id, 1);
    assert_eq!(store.take_events(), ["find", "enqueue"]);
    assert_eq!(store.len(), 1);
}

#[tokio::test]
async fn lookup_errors_propagate_without_enqueue_or_wake() {
    let enqueued = AtomicUsize::new(0);
    let woken = AtomicUsize::new(0);
    let result = ensure_active_task(
        || async { Err::<Option<Row>, _>(StoreError::Lookup) },
        || async {
            enqueued.fetch_add(1, Ordering::SeqCst);
            Ok(TaskEnqueueOutcome::Inserted(Store::row(
                1,
                TaskLifecycleState::Pending,
            )))
        },
        || {
            woken.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;
    assert_eq!(result, Err(StoreError::Lookup));
    assert_eq!(enqueued.load(Ordering::SeqCst), 0);
    assert_eq!(woken.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn enqueue_errors_propagate_without_wake() {
    for latest in [None, Some(Store::row(1, TaskLifecycleState::Succeeded))] {
        let woken = AtomicUsize::new(0);
        let result = ensure_active_task(
            || async { Ok(latest.clone()) },
            || async { Err::<TaskEnqueueOutcome<Row>, _>(StoreError::Insert) },
            || {
                woken.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(result, Err(StoreError::Insert), "{latest:?}");
        assert_eq!(woken.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn operations_run_lazily_and_in_order() {
    let store = Store::with(vec![Store::row(1, TaskLifecycleState::Canceled)]);
    let pending = store.ensure(None);
    // Building the future runs nothing.
    assert_eq!(store.take_events(), Vec::<&str>::new());
    assert_eq!(kind(&pending.await.unwrap()), "enqueued");
    assert_eq!(store.take_events(), ["find", "enqueue", "wake"]);
}

#[test]
fn outcome_accessors_return_the_decided_row() {
    let row = Store::row(3, TaskLifecycleState::Retry);
    for outcome in [
        EnsuredTask::Enqueued(row.clone()),
        EnsuredTask::AlreadyActive(row.clone()),
        EnsuredTask::PreviouslyFailed(row.clone()),
        EnsuredTask::DedupeKeyHeld(row.clone()),
    ] {
        assert_eq!(outcome.task(), &row);
        assert_eq!(outcome.into_task(), row);
    }
}
