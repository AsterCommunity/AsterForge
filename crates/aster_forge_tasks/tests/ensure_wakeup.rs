//! The `ensure_active_task` wake contract, asserted the way a product test does: the product
//! passes `|| wakeup.notify()` and observes the `TaskWakeup` with `TaskWakeup::observe`
//! (feature `test-support`). Consumers wake for `Enqueued` and `AlreadyActive` only.

use std::sync::Mutex;

use aster_forge_tasks::{
    EnsuredTask, LifecycleTaskRecord, TaskEnqueueOutcome, TaskLifecycleState, TaskRecord,
    TaskWakeup, ensure_active_task,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    id: i64,
    state: TaskLifecycleState,
}

impl LifecycleTaskRecord for Row {
    fn lifecycle_state(&self) -> TaskLifecycleState {
        self.state
    }
}

impl TaskRecord<&'static str> for Row {
    fn id(&self) -> i64 {
        self.id
    }

    fn kind(&self) -> &'static str {
        "texture_preview"
    }

    fn payload_json(&self) -> &'static str {
        "{}"
    }

    fn result_json(&self) -> Option<&str> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepoError {
    Lookup,
    Insert,
}

/// A product's task table for one target, with the insert's dedupe-key behavior chosen per test.
struct Repo {
    latest: Option<Row>,
    /// `Some(holder)`: the insert collides with the row that holds the dedupe key.
    key_holder: Option<Row>,
    inserted: Mutex<Vec<Row>>,
}

impl Repo {
    fn new(latest: Option<TaskLifecycleState>, key_holder: Option<TaskLifecycleState>) -> Self {
        Self {
            latest: latest.map(|state| Row { id: 1, state }),
            key_holder: key_holder.map(|state| Row { id: 1, state }),
            inserted: Mutex::new(Vec::new()),
        }
    }

    fn insert(&self) -> TaskEnqueueOutcome<Row> {
        if let Some(holder) = &self.key_holder {
            return TaskEnqueueOutcome::Deduplicated(holder.clone());
        }
        let row = Row {
            id: 2,
            state: TaskLifecycleState::Pending,
        };
        self.inserted.lock().unwrap().push(row.clone());
        TaskEnqueueOutcome::Inserted(row)
    }

    /// The product's ensure call site: the wake closure notifies the product's `TaskWakeup`.
    async fn ensure(&self, wakeup: &TaskWakeup) -> Result<EnsuredTask<Row>, RepoError> {
        ensure_active_task(
            || async { Ok(self.latest.clone()) },
            || async { Ok(self.insert()) },
            || wakeup.notify(),
        )
        .await
    }
}

#[tokio::test]
async fn every_latest_state_wakes_per_the_contract() {
    for state in TaskLifecycleState::ALL {
        let wakeup = TaskWakeup::default();
        let mut runner = wakeup.observe();
        let outcome = Repo::new(Some(state), None).ensure(&wakeup).await.unwrap();
        let (expected_outcome, wakes) = match state {
            TaskLifecycleState::Pending
            | TaskLifecycleState::Processing
            | TaskLifecycleState::Canceling
            | TaskLifecycleState::Retry => ("already_active", true),
            TaskLifecycleState::Failed => ("previously_failed", false),
            TaskLifecycleState::Succeeded | TaskLifecycleState::Canceled => ("enqueued", true),
        };
        assert_eq!(outcome.as_str(), expected_outcome, "{state:?}");
        assert_eq!(runner.take(), wakes, "{state:?}");
        assert!(!runner.take(), "{state:?}: one ensure is one wake at most");
    }
}

#[tokio::test]
async fn a_first_request_enqueues_and_wakes() {
    let wakeup = TaskWakeup::default();
    let mut runner = wakeup.observe();
    let repo = Repo::new(None, None);
    let outcome = repo.ensure(&wakeup).await.unwrap();
    assert!(matches!(outcome, EnsuredTask::Enqueued(_)));
    assert_eq!(repo.inserted.lock().unwrap().len(), 1);
    assert!(runner.take());
}

#[tokio::test]
async fn a_dedupe_collision_wakes_only_for_an_active_holder() {
    for holder in TaskLifecycleState::ALL {
        let wakeup = TaskWakeup::default();
        let mut runner = wakeup.observe();
        let outcome = Repo::new(None, Some(holder)).ensure(&wakeup).await.unwrap();
        let (expected_outcome, wakes) = if holder.is_active() {
            ("already_active", true)
        } else if holder == TaskLifecycleState::Failed {
            ("previously_failed", false)
        } else {
            ("dedupe_key_held", false)
        };
        assert_eq!(outcome.as_str(), expected_outcome, "{holder:?}");
        assert_eq!(runner.take(), wakes, "{holder:?}");
    }
}

#[tokio::test]
async fn failed_operations_never_wake() {
    let wakeup = TaskWakeup::default();
    let mut runner = wakeup.observe();
    let lookup = ensure_active_task(
        || async { Err::<Option<Row>, _>(RepoError::Lookup) },
        || async {
            Ok(TaskEnqueueOutcome::Inserted(Row {
                id: 1,
                state: TaskLifecycleState::Pending,
            }))
        },
        || wakeup.notify(),
    )
    .await;
    assert_eq!(lookup.unwrap_err(), RepoError::Lookup);
    assert!(!runner.take());

    let insert = ensure_active_task(
        || async { Ok::<Option<Row>, RepoError>(None) },
        || async { Err::<TaskEnqueueOutcome<Row>, _>(RepoError::Insert) },
        || wakeup.notify(),
    )
    .await;
    assert_eq!(insert.unwrap_err(), RepoError::Insert);
    assert!(!runner.take());
}

#[tokio::test]
async fn repeated_requests_for_an_active_task_coalesce_into_one_pending_wake() {
    let wakeup = TaskWakeup::default();
    let mut runner = wakeup.observe();
    let repo = Repo::new(Some(TaskLifecycleState::Pending), None);
    for _ in 0..3 {
        repo.ensure(&wakeup).await.unwrap();
    }
    assert!(runner.take());
    assert!(!runner.take());
    // The next request wakes again.
    repo.ensure(&wakeup).await.unwrap();
    assert!(runner.take());
}
