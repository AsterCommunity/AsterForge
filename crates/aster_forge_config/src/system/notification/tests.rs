use aster_forge_events::EventConnectionState;

use super::message::{ConfigReloadWorkerConfig, handle_config_reload_notification};
use super::supervisor::ConfigReloadReconnectPolicy;
use super::{
    ConfigChangeNotifier, ConfigReloadDecision, ConfigReloadMessage, ConfigReloadSource,
    ConfigReloadStatus, ConfigSyncBackend, ConfigSyncConfig, ConfigSyncRuntime,
    InMemoryConfigNotifier, SharedConfigChangeNotifier, build_config_sync_runtime,
};
use crate::ConfigCoreError;
use aster_forge_events::EventConnectionObservation;
use aster_forge_utils::id::RuntimeId;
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

/// The runtime id the tests call `name`: the same name is the same id, two names are two ids.
pub(super) fn rid(name: &str) -> RuntimeId {
    use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    let (high, low) = (hasher.hash_one(name), hasher.hash_one((name, 1_u8)));
    RuntimeId::parse(&format!("runtime-{high:016x}{low:016x}")).expect("a runtime id")
}

/// A runtime of `namespace` and the runtime id called `runtime_id` that subscribes through
/// `notifier`.
pub(super) fn runtime<N: ConfigChangeNotifier + 'static>(
    notifier: Arc<N>,
    namespace: ReverseDns,
    runtime_id: &str,
) -> ConfigSyncRuntime {
    ConfigSyncRuntime::new(
        namespace,
        rid(runtime_id),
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
    Channel(broadcast::Sender<ConfigReloadMessage>),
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
    async fn publish_reload(&self, _message: ConfigReloadMessage) -> crate::Result<()> {
        Ok(())
    }

    async fn subscribe(&self) -> crate::Result<super::ConfigNotification> {
        self.subscribe_attempts.fetch_add(1, Ordering::SeqCst);
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(SubscribeStep::Pending);
        match step {
            SubscribeStep::Fail => Err(crate::ConfigNotificationError::ChannelClosed.into()),
            SubscribeStep::Channel(sender) => {
                Ok(super::ConfigNotification::new(sender.subscribe()))
            }
            SubscribeStep::Pending => std::future::pending().await,
        }
    }
}

#[derive(Default)]
pub(super) struct TestConnectionObserver {
    observations: Mutex<Vec<EventConnectionObservation>>,
}

impl aster_forge_events::EventConnectionObserver for TestConnectionObserver {
    fn observe_event_connection(&self, observation: EventConnectionObservation) {
        self.observations.lock().unwrap().push(observation);
    }
}

impl TestConnectionObserver {
    pub(super) fn snapshot(&self) -> Vec<EventConnectionObservation> {
        self.observations.lock().unwrap().clone()
    }
}

/// A connection observer whose first call panics: for the observer-isolation tests, where the
/// isolation must keep the subscription alive so later observations still arrive.
pub(super) struct PanickingFirstObserver {
    calls: AtomicUsize,
    observations: Mutex<Vec<EventConnectionObservation>>,
}

impl aster_forge_events::EventConnectionObserver for PanickingFirstObserver {
    fn observe_event_connection(&self, observation: EventConnectionObservation) {
        let nth = self.calls.fetch_add(1, Ordering::SeqCst);
        self.observations.lock().unwrap().push(observation);
        assert!(nth != 0, "the first connection observation panics");
    }
}

impl PanickingFirstObserver {
    /// A fresh observer: its first observation panics, later ones record.
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            observations: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn snapshot(&self) -> Vec<EventConnectionObservation> {
        self.observations.lock().unwrap().clone()
    }
}

/// The subscription `runtime.reload_subscription(check, reconcile, reload)` builds, reconnecting
/// with `policy` instead of the production one.
pub(super) fn with_policy<'a, R, F>(
    runtime: &ConfigSyncRuntime,
    check: super::ConfigCheck<'a>,
    reconcile: R,
    reload: F,
    policy: ConfigReloadReconnectPolicy,
) -> super::ConfigReloadSubscription<'a, R, F> {
    super::ConfigReloadSubscription::new(
        runtime.notifier().cloned(),
        runtime.worker_config(),
        check,
        reconcile,
        reload,
        policy,
    )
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
