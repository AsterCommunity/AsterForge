use aster_forge_events::EventConnectionState;

#[cfg(not(feature = "redis-pubsub"))]
use super::CONFIG_SYNC_BACKEND_REDIS;
use super::{
    CONFIG_SYNC_BACKEND_DISABLED, ConfigChangeEvent, ConfigChangeNotifier,
    ConfigNotificationSource, ConfigReloadDecision, ConfigReloadMessage,
    ConfigReloadReconnectPolicy, ConfigReloadWorkerConfig, ConfigSyncConfig,
    ConfigSyncConnectionObservation, ConfigSyncEndpoint, ConfigSyncRuntime, InMemoryConfigNotifier,
    SharedConfigChangeNotifier, build_config_sync_runtime,
    build_config_sync_runtime_with_runtime_id, config_reload_reconnect_delay,
    decode_config_reload_transport_payload, handle_config_reload_notification,
};
use crate::ConfigCoreError;
use aster_forge_utils::reverse_dns::ReverseDns;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::broadcast;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

/// The namespace the tests' runtimes and messages use.
pub(super) const TEST_NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.test");
/// Another product's namespace, which a worker ignores.
pub(super) const OTHER_NAMESPACE: ReverseDns = ReverseDns::new("com.example.other");

/// A runtime of `namespace` and `runtime_id` that subscribes through `notifier`.
pub(super) fn runtime<N: ConfigChangeNotifier + 'static>(
    notifier: Arc<N>,
    namespace: ReverseDns,
    runtime_id: &str,
) -> ConfigSyncRuntime {
    ConfigSyncRuntime::with_notifier_for_test(
        namespace,
        runtime_id,
        notifier as SharedConfigChangeNotifier,
    )
}

/// A check whose store and cache are both empty: it reads, and never finds a change.
pub(super) fn quiet_check() -> super::ConfigCheck<'static> {
    static QUIET: std::sync::LazyLock<super::check_tests::Table> =
        std::sync::LazyLock::new(super::check_tests::Table::default);
    QUIET.check()
}

async fn wait_for_subscriber(notifier: &InMemoryConfigNotifier) {
    timeout(Duration::from_secs(1), async {
        while notifier.sender.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

pub(super) enum SubscribeStep {
    Fail,
    Channel(broadcast::Sender<ConfigChangeEvent>),
    Pending,
}

pub(super) struct ScriptedConfigNotifier {
    steps: Mutex<VecDeque<SubscribeStep>>,
    subscribe_attempts: AtomicUsize,
}

impl ScriptedConfigNotifier {
    pub(super) fn new(steps: impl IntoIterator<Item = SubscribeStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into_iter().collect()),
            subscribe_attempts: AtomicUsize::new(0),
        }
    }

    pub(super) fn subscribe_attempts(&self) -> usize {
        self.subscribe_attempts.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl ConfigChangeNotifier for ScriptedConfigNotifier {
    async fn publish_reload(&self, _message: ConfigReloadMessage) -> super::Result<()> {
        Ok(())
    }

    async fn subscribe(&self) -> super::Result<super::ConfigNotification> {
        self.subscribe_attempts.fetch_add(1, Ordering::SeqCst);
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(SubscribeStep::Pending);
        match step {
            SubscribeStep::Fail => Err(crate::ConfigNotificationError::Channel(
                broadcast::error::RecvError::Closed,
            )
            .into()),
            SubscribeStep::Channel(sender) => {
                Ok(super::ConfigNotification::new(sender.subscribe()))
            }
            SubscribeStep::Pending => std::future::pending().await,
        }
    }
}

#[derive(Default)]
pub(super) struct TestConnectionObserver {
    observations: Mutex<Vec<ConfigSyncConnectionObservation>>,
}

impl super::ConfigSyncConnectionObserver for TestConnectionObserver {
    fn observe_config_sync_connection(&self, observation: ConfigSyncConnectionObservation) {
        self.observations.lock().unwrap().push(observation);
    }
}

impl TestConnectionObserver {
    pub(super) fn snapshot(&self) -> Vec<ConfigSyncConnectionObservation> {
        self.observations.lock().unwrap().clone()
    }
}

fn zero_reconnect_policy() -> ConfigReloadReconnectPolicy {
    ConfigReloadReconnectPolicy {
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        stable_reset_after: Duration::from_secs(30),
        jitter_min_percent: 50,
        jitter_max_percent: 100,
    }
}

#[derive(Default)]
pub(super) struct TestReloadObserver {
    observations: Mutex<Vec<super::ConfigReloadObservation>>,
}

impl super::ConfigReloadObserver for TestReloadObserver {
    fn observe_config_reload(&self, observation: super::ConfigReloadObservation) {
        self.observations.lock().unwrap().push(observation);
    }
}

impl TestReloadObserver {
    pub(super) fn snapshot(&self) -> Vec<super::ConfigReloadObservation> {
        self.observations.lock().unwrap().clone()
    }
}

mod messages;
mod subscription;
mod supervisor;
mod worker;
