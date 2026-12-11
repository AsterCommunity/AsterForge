#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use super::runner::run_task_consumer;
use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::{collections::VecDeque, sync::Mutex};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::time::Instant;

#[derive(Clone, Copy, Default)]
enum ReleaseMode {
    #[default]
    Normal,
    Error,
    Panic,
    Pending,
}

struct InFlight(Arc<AtomicUsize>);
impl InFlight {
    fn enter(count: Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}
impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct Store {
    queue: Arc<Mutex<VecDeque<usize>>>,
    concurrency: Arc<AtomicUsize>,
    failing: Arc<AtomicBool>,
    claim_gate: Arc<Semaphore>,
    block_claim: Arc<AtomicBool>,
    empty_claim_once: Arc<AtomicBool>,
    claiming: Arc<Notify>,
    wake: crate::TaskWakeup,
    entered: mpsc::UnboundedSender<usize>,
    gates: Arc<Vec<Semaphore>>,
    released: Arc<Mutex<Vec<usize>>>,
    claims: Arc<Mutex<Vec<usize>>>,
    claim_panics: Arc<AtomicUsize>,
    claims_live: Arc<AtomicUsize>,
    executions_live: Arc<AtomicUsize>,
    releases_live: Arc<AtomicUsize>,
    release_mode: Arc<Mutex<ReleaseMode>>,
    ignore_cancel: bool,
    overclaim: bool,
    poll_interval: Duration,
}

impl Store {
    fn new(tasks: &[usize], concurrency: usize) -> (Self, mpsc::UnboundedReceiver<usize>) {
        let (entered, receiver) = mpsc::unbounded_channel();
        (
            Self {
                queue: Arc::new(Mutex::new(tasks.iter().copied().collect())),
                concurrency: Arc::new(AtomicUsize::new(concurrency)),
                failing: Arc::default(),
                claim_gate: Arc::new(Semaphore::new(0)),
                block_claim: Arc::default(),
                empty_claim_once: Arc::default(),
                claiming: Arc::default(),
                wake: crate::TaskWakeup::default(),
                entered,
                gates: Arc::new((0..16).map(|_| Semaphore::new(0)).collect()),
                released: Arc::default(),
                claims: Arc::default(),
                claim_panics: Arc::default(),
                claims_live: Arc::default(),
                executions_live: Arc::default(),
                releases_live: Arc::default(),
                release_mode: Arc::default(),
                ignore_cancel: false,
                overclaim: false,
                poll_interval: Duration::from_millis(10),
            },
            receiver,
        )
    }
}

/// An injected store failure.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Failure(&'static str);

impl TaskConsumer for Store {
    type Task = usize;
    type Error = Failure;
    fn name(&self) -> &'static str {
        "test"
    }
    fn concurrency(&self) -> usize {
        self.concurrency.load(Ordering::Acquire)
    }
    fn poll_interval(&self) -> Duration {
        self.poll_interval
    }
    fn wakeup(&self) -> &crate::TaskWakeup {
        &self.wake
    }
    async fn claim(&self, available: usize) -> Result<Vec<usize>, Self::Error> {
        let _in_flight = InFlight::enter(self.claims_live.clone());
        self.claims.lock().unwrap().push(available);
        self.claiming.notify_one();
        let mut left = self.claim_panics.load(Ordering::SeqCst);
        while left > 0 {
            match self.claim_panics.compare_exchange(
                left,
                left - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => panic!("injected claim panic"),
                Err(current) => left = current,
            }
        }
        let return_empty = self.empty_claim_once.swap(false, Ordering::AcqRel);
        if self.block_claim.load(Ordering::Acquire) {
            self.claim_gate.acquire().await.unwrap().forget();
        }
        if self.failing.load(Ordering::Acquire) {
            return Err(Failure("database unavailable"));
        }
        if return_empty {
            return Ok(Vec::new());
        }
        let mut queue = self.queue.lock().unwrap();
        let count = queue.len().min(available + usize::from(self.overclaim));
        Ok(queue.drain(..count).collect())
    }
    async fn execute(
        &self,
        task: usize,
        cancel: CancellationToken,
    ) -> Result<TaskDispatchOutcome, Self::Error> {
        let _in_flight = InFlight::enter(self.executions_live.clone());
        self.entered.send(task).unwrap();
        assert_ne!(task, 15, "injected handler panic");
        if self.ignore_cancel {
            self.gates[task].acquire().await.unwrap().forget();
        } else {
            tokio::select! {
                permit = self.gates[task].acquire() => { permit.unwrap().forget(); }
                () = cancel.cancelled() => {
                    self.released.lock().unwrap().push(task);
                    return Ok(TaskDispatchOutcome::default());
                }
            }
        }
        if task == 14 {
            return Err(Failure("injected execution error"));
        }
        Ok(TaskDispatchOutcome::succeeded())
    }
    async fn release_unstarted(&self, task: usize) -> Result<(), Self::Error> {
        let _in_flight = InFlight::enter(self.releases_live.clone());
        let mode = *self.release_mode.lock().unwrap();
        match mode {
            ReleaseMode::Normal => {}
            ReleaseMode::Error => return Err(Failure("injected release error")),
            ReleaseMode::Panic => panic!("injected release panic"),
            ReleaseMode::Pending => std::future::pending::<()>().await,
        }
        self.released.lock().unwrap().push(task);
        Ok(())
    }
}

fn config() -> TaskConsumerConfig {
    TaskConsumerConfig {
        drain_timeout: Duration::from_millis(30),
        cancellation_timeout: Duration::from_millis(30),
    }
}

async fn receive(receiver: &mut mpsc::UnboundedReceiver<usize>) -> usize {
    tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn until(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !predicate() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn independent_consumers_claim_different_tasks_without_a_leader() {
    let (store, mut entered) = Store::new(&[0, 1], 1);
    let stop_a = CancellationToken::new();
    let stop_b = CancellationToken::new();
    let a = TaskRuntimeStatus::new();
    let b = TaskRuntimeStatus::new();
    let first = tokio::spawn(run_task_consumer(
        store.clone(),
        stop_a.clone(),
        config(),
        a.clone(),
    ));
    let second = tokio::spawn(run_task_consumer(
        store.clone(),
        stop_b.clone(),
        config(),
        b.clone(),
    ));
    assert_ne!(receive(&mut entered).await, receive(&mut entered).await);
    assert_eq!(a.active(), 1);
    assert_eq!(b.active(), 1);
    stop_a.cancel();
    first.await.unwrap().unwrap();
    assert!(!a.ready());
    assert!(b.ready(), "one runner must not clear another runner status");
    stop_b.cancel();
    second.await.unwrap().unwrap();
    assert!(!a.ready());
    assert!(!b.ready());
}

#[tokio::test]
async fn fills_a_free_slot_without_waiting_for_the_slowest_task() {
    let (store, mut entered) = Store::new(&[0, 1, 2], 2);
    let stop = CancellationToken::new();
    let status = TaskRuntimeStatus::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        status.clone(),
    ));
    assert_eq!(receive(&mut entered).await, 0);
    assert_eq!(receive(&mut entered).await, 1);
    store.gates[1].add_permits(1);
    assert_eq!(receive(&mut entered).await, 2);
    assert_eq!(status.active(), 2);
    assert!(
        store
            .claims
            .lock()
            .unwrap()
            .iter()
            .skip(1)
            .all(|slots| *slots <= 1)
    );
    stop.cancel();
    let report = runner.await.unwrap().unwrap();
    assert_eq!(report.stats.succeeded, 1);
    assert_eq!(report.abandoned, 0);
}

#[tokio::test]
async fn pending_claim_does_not_block_other_handlers_or_shutdown_deadlines() {
    let (store, mut entered) = Store::new(&[0, 1, 2, 3], 3);
    let stop = CancellationToken::new();
    let status = TaskRuntimeStatus::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        status.clone(),
    ));
    assert_eq!(receive(&mut entered).await, 0);
    assert_eq!(receive(&mut entered).await, 1);
    assert_eq!(receive(&mut entered).await, 2);

    store.block_claim.store(true, Ordering::Release);
    store.gates[1].add_permits(1);
    until(|| store.claims.lock().unwrap().len() >= 2).await;

    store.gates[2].add_permits(1);
    until(|| status.active() == 1).await;
    stop.cancel();
    let report = tokio::time::timeout(Duration::from_secs(1), runner)
        .await
        .expect("shutdown deadline must not wait for a blocked claim")
        .unwrap()
        .unwrap();
    assert_eq!(report.stats.succeeded, 2);
    assert_eq!(report.abandoned, 0);
    assert_eq!(
        store
            .queue
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![3]
    );
}

#[tokio::test]
async fn shutdown_drains_only_owned_work_and_does_not_claim_the_queue() {
    let (store, mut entered) = Store::new(&[0, 1], 1);
    let stop = CancellationToken::new();
    let status = TaskRuntimeStatus::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        status.clone(),
    ));
    assert_eq!(receive(&mut entered).await, 0);
    stop.cancel();
    until(|| !status.ready()).await;
    store.gates[0].add_permits(1);
    let report = runner.await.unwrap().unwrap();
    assert_eq!(report.stats.succeeded, 1);
    assert_eq!(
        store
            .queue
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert!(store.released.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_during_claim_releases_without_starting_a_handler() {
    let (store, mut entered) = Store::new(&[0], 1);
    store.block_claim.store(true, Ordering::Release);
    let stop = CancellationToken::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        TaskConsumerConfig {
            drain_timeout: Duration::from_secs(2),
            cancellation_timeout: Duration::from_secs(2),
        },
        TaskRuntimeStatus::new(),
    ));
    store.claiming.notified().await;
    stop.cancel();
    store.claim_gate.add_permits(1);
    runner.await.unwrap().unwrap();
    assert!(entered.try_recv().is_err());
    assert_eq!(*store.released.lock().unwrap(), vec![0]);
}

#[tokio::test]
async fn uncooperative_work_is_abandoned_without_early_lease_release() {
    let (mut store, mut entered) = Store::new(&[0], 1);
    store.ignore_cancel = true;
    let stop = CancellationToken::new();
    let status = TaskRuntimeStatus::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        status.clone(),
    ));
    receive(&mut entered).await;
    stop.cancel();
    assert_eq!(runner.await.unwrap().unwrap().abandoned, 1);
    assert!(store.released.lock().unwrap().is_empty());
    assert_eq!(status.active(), 0);
    assert!(!status.ready());
}

#[tokio::test]
async fn idle_health_recovers_after_database_errors_without_notification() {
    let (store, _) = Store::new(&[], 1);
    store.failing.store(true, Ordering::Release);
    let stop = CancellationToken::new();
    let status = TaskRuntimeStatus::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        status.clone(),
    ));
    store.claiming.notified().await;
    assert!(!status.ready());
    store.failing.store(false, Ordering::Release);
    until(|| status.ready()).await;
    assert_eq!(status.active(), 0);
    stop.cancel();
    runner.await.unwrap().unwrap();
}

#[tokio::test]
async fn paused_consumer_resumes_with_dynamic_capacity() {
    let (store, mut entered) = Store::new(&[0], 0);
    let stop = CancellationToken::new();
    let status = TaskRuntimeStatus::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        status.clone(),
    ));
    until(|| status.ready()).await;
    assert!(store.claims.lock().unwrap().is_empty());
    store.concurrency.store(1, Ordering::Release);
    assert_eq!(receive(&mut entered).await, 0);
    stop.cancel();
    runner.await.unwrap().unwrap();
}

#[tokio::test]
async fn excess_claims_are_released_instead_of_queued_behind_capacity() {
    let (mut store, mut entered) = Store::new(&[0, 1], 1);
    store.overclaim = true;
    let stop = CancellationToken::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        TaskRuntimeStatus::new(),
    ));
    assert_eq!(receive(&mut entered).await, 0);
    assert_eq!(*store.released.lock().unwrap(), vec![1]);
    stop.cancel();
    runner.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancelled_before_start_does_not_touch_storage() {
    let (store, _) = Store::new(&[0], 1);
    let stop = CancellationToken::new();
    stop.cancel();
    run_task_consumer(store.clone(), stop, config(), TaskRuntimeStatus::new())
        .await
        .unwrap();
    assert!(store.claims.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_shutdown_budgets_fail_without_claiming() {
    for budget in [Duration::MAX, Duration::from_secs(86_401)] {
        let (store, _) = Store::new(&[0], 1);
        let result = run_task_consumer(
            store.clone(),
            CancellationToken::new(),
            TaskConsumerConfig {
                drain_timeout: budget,
                cancellation_timeout: Duration::from_secs(1),
            },
            TaskRuntimeStatus::new(),
        )
        .await;
        assert!(result.is_err());
        assert!(store.claims.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn dropping_consumer_clears_liveness_without_releasing_active_leases() {
    let (store, mut entered) = Store::new(&[0], 1);
    let status = TaskRuntimeStatus::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        CancellationToken::new(),
        config(),
        status.clone(),
    ));
    receive(&mut entered).await;
    assert!(status.ready());
    runner.abort();
    assert!(runner.await.unwrap_err().is_cancelled());
    assert!(!status.ready());
    assert_eq!(status.active(), 0);
    assert!(store.released.lock().unwrap().is_empty());
}

#[tokio::test]
async fn panic_and_execution_error_do_not_stop_unrelated_tasks() {
    let (store, mut entered) = Store::new(&[15, 14, 0], 2);
    let stop = CancellationToken::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        TaskRuntimeStatus::new(),
    ));
    assert_eq!(receive(&mut entered).await, 15);
    assert_eq!(receive(&mut entered).await, 14);
    assert_eq!(receive(&mut entered).await, 0);
    store.gates[14].add_permits(1);
    store.gates[0].add_permits(1);
    until(|| store.queue.lock().unwrap().is_empty()).await;
    stop.cancel();
    let report = runner.await.unwrap().unwrap();
    assert_eq!(report.execution_errors, 2);
    assert_eq!(report.stats.succeeded, 1);
}
#[tokio::test(start_paused = true)]
async fn empty_queue_and_failed_claims_preserve_polling_backoff() {
    for failing in [false, true] {
        let (store, _entered) = Store::new(&[], 1);
        store.failing.store(failing, Ordering::Release);
        let stop = CancellationToken::new();
        let runner = tokio::spawn(run_task_consumer(
            store.clone(),
            stop.clone(),
            config(),
            TaskRuntimeStatus::new(),
        ));
        until(|| {
            store.claims.lock().unwrap().len() == 1 && store.claims_live.load(Ordering::SeqCst) == 0
        })
        .await;
        tokio::task::yield_now().await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            store.claims.lock().unwrap().len(),
            1,
            "idle/error may not hot-spin"
        );
        tokio::time::advance(Duration::from_millis(9)).await;
        tokio::task::yield_now().await;
        assert_eq!(store.claims.lock().unwrap().len(), 1);
        tokio::time::advance(if failing {
            Duration::from_secs(5)
        } else {
            Duration::from_millis(1)
        })
        .await;
        until(|| store.claims.lock().unwrap().len() == 2).await;
        stop.cancel();
        let report = runner.await.unwrap().unwrap();
        assert_eq!(report.claim_errors, if failing { 2 } else { 0 });
    }
}

#[tokio::test]
async fn notification_wakes_idle_consumer_and_claim_panic_recovers() {
    let (store, mut entered) = Store::new(&[], 1);
    store.claim_panics.store(1, Ordering::SeqCst);
    let stop = CancellationToken::new();
    let status = TaskRuntimeStatus::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        status.clone(),
    ));
    store.claiming.notified().await;
    until(|| store.claims_live.load(Ordering::SeqCst) == 0).await;
    assert!(!status.ready());
    store.queue.lock().unwrap().push_back(0);
    store.wake.notify();
    receive(&mut entered).await;
    assert!(status.ready());
    stop.cancel();
    let report = runner.await.unwrap().unwrap();
    assert_eq!(report.claim_errors, 1);
    assert_eq!(report.execution_errors, 0);
}

#[tokio::test]
async fn pending_release_does_not_block_handler_progress_or_shutdown() {
    let (mut store, mut entered) = Store::new(&[0, 1], 1);
    store.overclaim = true;
    *store.release_mode.lock().unwrap() = ReleaseMode::Pending;
    let stop = CancellationToken::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        TaskRuntimeStatus::new(),
    ));
    receive(&mut entered).await;
    until(|| store.releases_live.load(Ordering::SeqCst) == 1).await;
    store.gates[0].add_permits(1);
    until(|| store.executions_live.load(Ordering::SeqCst) == 0).await;
    stop.cancel();
    let report = tokio::time::timeout(Duration::from_secs(1), runner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(report.stats.succeeded, 1);
    assert_eq!(report.abandoned, 0);
    assert_eq!(report.abandoned_releases, 1);
    assert_eq!(
        store.releases_live.load(Ordering::SeqCst),
        0,
        "abort must be joined before returning"
    );
    assert!(store.released.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_or_panicked_releases_preserve_unrelated_execution() {
    for mode in [ReleaseMode::Error, ReleaseMode::Panic] {
        let (mut store, mut entered) = Store::new(&[0, 1], 1);
        store.overclaim = true;
        *store.release_mode.lock().unwrap() = mode;
        let stop = CancellationToken::new();
        let runner = tokio::spawn(run_task_consumer(
            store.clone(),
            stop.clone(),
            config(),
            TaskRuntimeStatus::new(),
        ));
        receive(&mut entered).await;
        store.gates[0].add_permits(1);
        until(|| store.executions_live.load(Ordering::SeqCst) == 0).await;
        stop.cancel();
        let report = runner.await.unwrap().unwrap();
        assert_eq!(report.stats.succeeded, 1);
        assert_eq!(report.release_errors, 1);
        assert_eq!(report.execution_errors, 0);
    }
}

#[tokio::test]
async fn dropping_runner_aborts_pending_claim_and_release_io() {
    for release in [false, true] {
        let (mut store, mut entered) = Store::new(&[0, 1], 1);
        store.overclaim = release;
        store.block_claim.store(!release, Ordering::Release);
        if release {
            *store.release_mode.lock().unwrap() = ReleaseMode::Pending;
        }
        let runner = tokio::spawn(run_task_consumer(
            store.clone(),
            CancellationToken::new(),
            config(),
            TaskRuntimeStatus::new(),
        ));
        if release {
            receive(&mut entered).await;
            until(|| store.releases_live.load(Ordering::SeqCst) > 0).await;
        } else {
            store.claiming.notified().await;
        }
        runner.abort();
        assert!(runner.await.unwrap_err().is_cancelled());
        until(|| {
            store.claims_live.load(Ordering::SeqCst)
                + store.releases_live.load(Ordering::SeqCst)
                + store.executions_live.load(Ordering::SeqCst)
                == 0
        })
        .await;
        store.claim_gate.add_permits(1);
        tokio::task::yield_now().await;
        assert_eq!(
            store.queue.lock().unwrap().len(),
            if release { 0 } else { 2 },
            "an aborted claim must not continue acquiring leases"
        );
    }
}

#[tokio::test]
async fn capacity_reduction_during_claim_releases_excess_claims() {
    let (store, mut entered) = Store::new(&[0, 1], 2);
    store.block_claim.store(true, Ordering::Release);
    let stop = CancellationToken::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        TaskRuntimeStatus::new(),
    ));
    store.claiming.notified().await;
    store.concurrency.store(1, Ordering::Release);
    store.claim_gate.add_permits(1);
    assert_eq!(receive(&mut entered).await, 0);
    until(|| store.released.lock().unwrap().len() == 1).await;
    assert_eq!(*store.released.lock().unwrap(), vec![1]);
    stop.cancel();
    runner.await.unwrap().unwrap();
}
#[tokio::test]
async fn defaults_and_liveness_track_the_local_runner_during_store_failure() {
    let config = TaskConsumerConfig::default();
    assert_eq!(config.drain_timeout, Duration::from_secs(20));
    assert_eq!(config.cancellation_timeout, Duration::from_secs(5));
    let (store, _entered) = Store::new(&[], 1);
    store.failing.store(true, Ordering::Release);
    let status = TaskRuntimeStatus::new();
    assert!(!status.is_running());
    let stop = CancellationToken::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config,
        status.clone(),
    ));
    store.claiming.notified().await;
    assert!(status.is_running());
    assert!(!status.ready());
    stop.cancel();
    runner.await.unwrap().unwrap();
    assert!(!status.is_running());
}
#[tokio::test(start_paused = true)]
async fn completion_during_claim_refills_remaining_slots_without_poll_delay() {
    let (mut store, mut entered) = Store::new(&[0, 1, 2, 3, 4], 3);
    store.poll_interval = Duration::from_mins(1);
    let status = TaskRuntimeStatus::new();
    let stop = CancellationToken::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        status.clone(),
    ));
    for id in [0, 1, 2] {
        assert_eq!(receive(&mut entered).await, id);
    }
    store.block_claim.store(true, Ordering::Release);
    store.gates[0].add_permits(1);
    until(|| store.claims.lock().unwrap().len() == 2).await;
    store.gates[1].add_permits(1);
    until(|| status.active() == 1).await;
    store.claim_gate.add_permits(2);
    // Each receive has a one-second bound, far below the sixty-second poll.
    let a = receive(&mut entered).await;
    let b = receive(&mut entered).await;
    assert!(a == 3 || a == 4);
    assert!(b == 3 || b == 4);
    assert_ne!(a, b);
    stop.cancel();
    runner.await.unwrap().unwrap();
}
async fn settle() {
    for _ in 0..128 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn five_idle_lanes_all_wake_and_only_target_executes_without_timer() {
    let wake = crate::TaskWakeup::default();
    let stop = CancellationToken::new();
    let mut stores = Vec::new();
    let mut receivers = Vec::new();
    let mut runners = Vec::new();
    for _ in 0..5 {
        let (mut store, entered) = Store::new(&[], 1);
        store.poll_interval = Duration::from_mins(1);
        store.wake = wake.clone();
        runners.push(tokio::spawn(run_task_consumer(
            store.clone(),
            stop.clone(),
            config(),
            TaskRuntimeStatus::new(),
        )));
        stores.push(store);
        receivers.push(entered);
    }
    settle().await;
    assert!(
        stores
            .iter()
            .all(|store| store.claims.lock().unwrap().len() == 1)
    );
    let enqueued = Instant::now();
    stores[4].queue.lock().unwrap().push_back(0);
    wake.notify();
    settle().await;
    assert_eq!(receivers[4].try_recv().unwrap(), 0);
    assert!(
        receivers[..4]
            .iter_mut()
            .all(|receiver| receiver.try_recv().is_err())
    );
    assert_eq!(
        Instant::now(),
        enqueued,
        "enqueue must not wait for polling"
    );
    assert!(
        stores
            .iter()
            .all(|store| store.claims.lock().unwrap().len() == 2)
    );
    stop.cancel();
    for runner in runners {
        runner.await.unwrap().unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn notification_during_empty_claim_is_retained_after_claim_returns() {
    let (mut store, mut entered) = Store::new(&[], 1);
    store.poll_interval = Duration::from_mins(1);
    store.block_claim.store(true, Ordering::Release);
    store.empty_claim_once.store(true, Ordering::Release);
    let stop = CancellationToken::new();
    let runner = tokio::spawn(run_task_consumer(
        store.clone(),
        stop.clone(),
        config(),
        TaskRuntimeStatus::new(),
    ));
    settle().await;
    assert_eq!(store.claims_live.load(Ordering::SeqCst), 1);
    store.queue.lock().unwrap().push_back(0);
    let enqueued = Instant::now();
    store.wake.notify();
    settle().await;
    store.block_claim.store(false, Ordering::Release);
    store.claim_gate.add_permits(1);
    settle().await;
    assert_eq!(entered.try_recv().unwrap(), 0);
    assert_eq!(Instant::now(), enqueued);
    stop.cancel();
    runner.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn startup_discovers_enqueue_before_subscription_without_notification() {
    let (mut store, mut entered) = Store::new(&[0], 1);
    store.poll_interval = Duration::from_mins(1);
    store.wake.notify();
    let stop = CancellationToken::new();
    let started = Instant::now();
    let runner = tokio::spawn(run_task_consumer(
        store,
        stop.clone(),
        config(),
        TaskRuntimeStatus::new(),
    ));
    settle().await;
    assert_eq!(entered.try_recv().unwrap(), 0);
    assert_eq!(Instant::now(), started);
    stop.cancel();
    runner.await.unwrap().unwrap();
}

/// An outage of N failed claims logs one WARN, N - 1 DEBUG repeats and one INFO when claims
/// succeed again (#294 P3).
#[tokio::test(start_paused = true)]
async fn repeated_claim_failures_warn_once_and_recovery_logs_info() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    const FAILED: &str = "task consumer claim failed; retrying with backoff";
    let logs = CapturedLogs::new();
    let (store, _) = Store::new(&[], 1);
    store.failing.store(true, Ordering::Release);
    let stop = CancellationToken::new();
    let status = TaskRuntimeStatus::new();
    let (report, ()) = logs
        .capture_future(async {
            tokio::join!(
                run_task_consumer(store.clone(), stop.clone(), config(), status.clone()),
                async {
                    for _ in 0..3 {
                        store.claiming.notified().await;
                    }
                    store.failing.store(false, Ordering::Release);
                    while !status.ready() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    stop.cancel();
                }
            )
        })
        .await;
    let report = report.unwrap();
    assert!(report.claim_errors >= 3, "{report:?}");

    let events = logs.events();
    let failures = events
        .iter()
        .filter(|event| event.message == FAILED)
        .map(|event| event.level)
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), report.claim_errors, "{}", logs.text());
    assert_eq!(failures[0], Level::Warn, "{}", logs.text());
    assert!(
        failures[1..].iter().all(|level| *level == Level::Debug),
        "{}",
        logs.text()
    );
    let recoveries = events
        .iter()
        .filter(|event| event.message == "task consumer claims recovered")
        .collect::<Vec<_>>();
    assert_eq!(recoveries.len(), 1, "{}", logs.text());
    assert_eq!(recoveries[0].level, Level::Info);
    // The product's error text reaches DEBUG only, escaped, once per failed claim; WARN and INFO
    // carry the classification.
    let product_errors = events
        .iter()
        .filter(|event| {
            event
                .fields
                .iter()
                .any(|(_, value)| value.contains("database unavailable"))
        })
        .collect::<Vec<_>>();
    assert_eq!(product_errors.len(), report.claim_errors, "{}", logs.text());
    for event in product_errors {
        assert_eq!(event.level, Level::Debug, "{}", logs.text());
        assert_eq!(event.message, "task consumer claim failed");
        assert_eq!(event.field("error"), Some("\"database unavailable\""));
    }
}

/// Execution failures are edge-triggered (#294 P3): the first of a run at WARN, repeats at
/// DEBUG, and the first success after them at INFO.
#[tokio::test]
async fn repeated_execution_failures_warn_once_and_recovery_logs_info() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    const FAILED: &str = "task consumer execution failed";
    let logs = CapturedLogs::new();
    let (store, mut entered) = Store::new(&[14, 14, 0], 1);
    store.gates[14].add_permits(2);
    store.gates[0].add_permits(1);
    let stop = CancellationToken::new();
    let (report, ()) = logs
        .capture_future(async {
            tokio::join!(
                run_task_consumer(
                    store.clone(),
                    stop.clone(),
                    config(),
                    TaskRuntimeStatus::new()
                ),
                async {
                    for _ in 0..3 {
                        receive(&mut entered).await;
                    }
                    until(|| store.queue.lock().unwrap().is_empty()).await;
                    // The last task finished before the runner stops.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    stop.cancel();
                }
            )
        })
        .await;
    assert_eq!(report.unwrap().execution_errors, 2);

    let events = logs.events();
    let failures = events
        .iter()
        .filter(|event| event.message == FAILED && event.field("error_kind").is_some())
        .map(|event| event.level)
        .collect::<Vec<_>>();
    assert_eq!(failures, [Level::Warn, Level::Debug], "{}", logs.text());
    let recoveries = events
        .iter()
        .filter(|event| event.message == "task consumer executions recovered")
        .map(|event| event.level)
        .collect::<Vec<_>>();
    assert_eq!(recoveries, [Level::Info], "{}", logs.text());
}
