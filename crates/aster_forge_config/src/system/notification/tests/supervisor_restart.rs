//! Unexpected supervisor-end recovery: the events supervisor's contract is to run until
//! shutdown, so an end (or a closed updates channel) before shutdown is logged once and
//! supervision restarts after a bounded, jittered, shutdown-aware backoff. Shutdown still exits
//! at once, and repeated immediate ends cannot hot-loop.

use super::*;
use aster_forge_events::EventSubscriptionUpdate;
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::mpsc;
use tokio::time::advance;

/// What one scripted supervisor attempt does when polled.
#[derive(Clone)]
enum FakeMode {
    /// The supervisor resolves at once, breaking the events supervisor contract.
    End,
    /// The supervisor stays healthy and waits forever.
    Pending,
    /// The supervisor drops its updates sender without ending.
    DropSender,
    /// The supervisor sends one update and then stays pending.
    SendItem(ConfigReloadMessage),
}

/// The script over all supervisor attempts: each attempt takes the next mode, then
/// `default_mode`, and counts how many attempts were polled.
struct FakeScript {
    modes: Mutex<VecDeque<FakeMode>>,
    default_mode: FakeMode,
    attempts: AtomicUsize,
}

impl FakeScript {
    fn new(modes: impl IntoIterator<Item = FakeMode>, default_mode: FakeMode) -> Arc<Self> {
        Arc::new(Self {
            modes: Mutex::new(modes.into_iter().collect()),
            default_mode,
            attempts: AtomicUsize::new(0),
        })
    }

    fn next_mode(&self) -> FakeMode {
        self.modes
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or_else(|| self.default_mode.clone())
    }

    fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }
}

async fn fake_supervisor(
    mode: FakeMode,
    script: Arc<FakeScript>,
    updates_tx: mpsc::Sender<EventSubscriptionUpdate<ConfigReloadMessage>>,
) {
    script.attempts.fetch_add(1, Ordering::SeqCst);
    match mode {
        FakeMode::End => {}
        FakeMode::Pending => std::future::pending::<()>().await,
        FakeMode::DropSender => {
            drop(updates_tx);
            std::future::pending::<()>().await;
        }
        FakeMode::SendItem(message) => {
            let sent = updates_tx
                .send(EventSubscriptionUpdate::Item(message))
                .await
                .is_ok();
            assert!(sent, "the reload loop must keep the updates receiver alive");
            std::future::pending::<()>().await;
        }
    }
}

fn restart_policy(
    initial_ms: u64,
    max_ms: u64,
    stable_reset_after: Duration,
) -> ConfigReloadReconnectPolicy {
    ConfigReloadReconnectPolicy {
        initial_delay: Duration::from_millis(initial_ms),
        max_delay: Duration::from_millis(max_ms),
        stable_reset_after,
        jitter_min_percent: 100,
        jitter_max_percent: 100,
    }
}

// Keep runnable work on the paused runtime so idle time never advances implicitly.
async fn pump() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

async fn tick(milliseconds: u64) {
    advance(Duration::from_millis(milliseconds)).await;
    pump().await;
}

struct ScriptedWorker {
    shutdown: CancellationToken,
    task: Option<tokio::task::JoinHandle<crate::Result<()>>>,
    reloads: Arc<Mutex<Vec<ConfigReloadMessage>>>,
    logs: CapturedLogs,
}

impl ScriptedWorker {
    fn start(script: Arc<FakeScript>, policy: ConfigReloadReconnectPolicy) -> Self {
        let shutdown = CancellationToken::new();
        let reloads = Arc::new(Mutex::new(Vec::new()));
        let logs = CapturedLogs::new();
        let worker_shutdown = shutdown.clone();
        let worker_reloads = reloads.clone();
        let capture = logs.clone();
        let task = tokio::spawn(async move {
            capture
                .capture_future(async move {
                    let notifier = Arc::new(InMemoryConfigNotifier::default());
                    let mut reconcile = || async { Ok(()) };
                    let reload_target = worker_reloads.clone();
                    let mut reload = move |message| {
                        let reload_target = reload_target.clone();
                        async move {
                            reload_target.lock().expect("reloads lock").push(message);
                            Ok(())
                        }
                    };
                    with_policy(
                        &runtime(notifier, TEST_NAMESPACE, "node-a"),
                        quiet_check(),
                        &mut reconcile,
                        &mut reload,
                        policy,
                    )
                    .run_supervised(worker_shutdown, move |_shutdown, updates_tx| {
                        let mode = script.next_mode();
                        fake_supervisor(mode, script.clone(), updates_tx)
                    })
                    .await
                })
                .await
        });
        Self {
            shutdown,
            task: Some(task),
            reloads,
            logs,
        }
    }

    fn reloads(&self) -> Vec<ConfigReloadMessage> {
        self.reloads.lock().expect("reloads lock").clone()
    }

    fn warn_count(&self) -> usize {
        self.logs
            .events()
            .iter()
            .filter(|event| event.level == Level::Warn)
            .count()
    }

    /// Cancels shutdown and asserts the loop ended at once.
    async fn stop(&mut self) -> crate::Result<()> {
        self.shutdown.cancel();
        pump().await;
        let task = self.task.take().expect("the worker is still running");
        assert!(
            task.is_finished(),
            "shutdown must end the subscription loop at once"
        );
        task.await.expect("worker task")
    }
}

#[tokio::test(start_paused = true)]
async fn unexpected_supervisor_end_restarts_supervision_and_keeps_reloading() {
    let message = ConfigReloadMessage::new(TEST_NAMESPACE, rid("node-b"), ["feature"]);
    let script = FakeScript::new(
        [FakeMode::End, FakeMode::SendItem(message.clone())],
        FakeMode::Pending,
    );
    let mut worker = ScriptedWorker::start(
        script.clone(),
        restart_policy(100, 100, Duration::from_secs(30)),
    );
    pump().await;
    assert_eq!(script.attempts(), 1, "the first attempt ended at once");
    assert_eq!(
        worker.reloads(),
        [] as [ConfigReloadMessage; 0],
        "the first attempt ended before any reload"
    );
    assert_eq!(
        worker
            .logs
            .events()
            .iter()
            .filter(|event| event.level == Level::Warn
                && event.field("reason") == Some("subscription_supervisor_ended"))
            .count(),
        1,
        "the unexpected end is reported once at WARN: {}",
        worker.logs.text()
    );

    tick(99).await;
    assert_eq!(script.attempts(), 1, "the restart waits for the backoff");
    tick(1).await;
    assert_eq!(script.attempts(), 2, "supervision restarts at the deadline");
    assert_eq!(
        worker.reloads(),
        [message],
        "reload keeps working after the restart"
    );
    assert!(
        worker
            .logs
            .events()
            .iter()
            .any(|event| event.level == Level::Info
                && event.message == "config reload subscription supervisor recovered"),
        "an update from the restarted supervisor ends the failure run at INFO: {}",
        worker.logs.text()
    );

    worker.stop().await.expect("clean shutdown");
    assert_eq!(
        script.attempts(),
        2,
        "shutdown starts no replacement attempt"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_exits_immediately_without_restart_or_warning() {
    let script = FakeScript::new([FakeMode::Pending], FakeMode::Pending);
    let mut worker = ScriptedWorker::start(
        script.clone(),
        restart_policy(100, 100, Duration::from_secs(30)),
    );
    pump().await;
    assert_eq!(script.attempts(), 1);
    let result = worker.stop().await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        script.attempts(),
        1,
        "shutdown starts no replacement attempt"
    );
    assert_eq!(
        worker.warn_count(),
        0,
        "a normal shutdown logs no warning: {}",
        worker.logs.text()
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_restart_backoff_exits_without_another_attempt() {
    let script = FakeScript::new([FakeMode::End], FakeMode::Pending);
    let mut worker = ScriptedWorker::start(
        script.clone(),
        restart_policy(1_000, 1_000, Duration::from_secs(30)),
    );
    pump().await;
    assert_eq!(script.attempts(), 1);
    assert_eq!(worker.warn_count(), 1, "{}", worker.logs.text());
    assert!(
        !worker.task.as_ref().expect("running").is_finished(),
        "the loop waits in the restart backoff"
    );
    let result = worker.stop().await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(script.attempts(), 1, "shutdown cancels the restart wait");
    tick(5_000).await;
    assert_eq!(
        script.attempts(),
        1,
        "time does not revive the stopped loop"
    );
    assert_eq!(worker.warn_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn restart_backoff_bounds_repeated_immediate_ends() {
    let script = FakeScript::new([], FakeMode::End);
    let mut worker = ScriptedWorker::start(
        script.clone(),
        restart_policy(100, 400, Duration::from_secs(30)),
    );
    pump().await;
    assert_eq!(script.attempts(), 1);

    tick(99).await;
    assert_eq!(script.attempts(), 1, "no restart before 100ms");
    tick(1).await;
    assert_eq!(script.attempts(), 2, "restart after 100ms");
    tick(199).await;
    assert_eq!(script.attempts(), 2, "no restart before 200ms");
    tick(1).await;
    assert_eq!(script.attempts(), 3, "restart after 200ms");
    tick(399).await;
    assert_eq!(script.attempts(), 3, "no restart before the capped 400ms");
    tick(1).await;
    assert_eq!(script.attempts(), 4);
    tick(399).await;
    assert_eq!(script.attempts(), 4, "the delay stays capped at 400ms");
    tick(1).await;
    assert_eq!(script.attempts(), 5);

    assert_eq!(
        worker.warn_count(),
        1,
        "repeated immediate ends log once at WARN, repeats at DEBUG: {}",
        worker.logs.text()
    );
    assert!(
        worker
            .logs
            .events()
            .iter()
            .any(|event| event.level == Level::Debug
                && event.field("reason") == Some("subscription_supervisor_ended")),
        "{}",
        worker.logs.text()
    );
    worker.stop().await.expect("clean shutdown");
}

#[tokio::test(start_paused = true)]
async fn closed_updates_channel_restarts_supervision_and_keeps_reloading() {
    let message = ConfigReloadMessage::new(TEST_NAMESPACE, rid("node-b"), ["feature"]);
    let script = FakeScript::new(
        [FakeMode::DropSender, FakeMode::SendItem(message.clone())],
        FakeMode::Pending,
    );
    let mut worker = ScriptedWorker::start(
        script.clone(),
        restart_policy(100, 100, Duration::from_secs(30)),
    );
    pump().await;
    assert_eq!(script.attempts(), 1);
    assert_eq!(
        worker.reloads(),
        [] as [ConfigReloadMessage; 0],
        "the closed channel happened before any reload"
    );
    assert_eq!(worker.warn_count(), 1, "{}", worker.logs.text());
    tick(99).await;
    assert_eq!(
        script.attempts(),
        1,
        "a closed updates channel waits the backoff before restarting"
    );
    tick(1).await;
    assert_eq!(script.attempts(), 2);
    assert_eq!(worker.reloads(), [message]);
    worker.stop().await.expect("clean shutdown");
}
