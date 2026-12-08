use aster_forge_utils::reverse_dns::ReverseDns;
use std::future::Future;
use tokio_util::sync::CancellationToken;

use crate::Result;

use super::check::ConfigCheck;
use super::message::{ConfigNotificationSource, ConfigReloadMessage, ConfigReloadWorkerConfig};
use super::notifier::SharedConfigChangeNotifier;
use super::supervisor::{
    ConfigReloadObserver, ConfigSyncConnectionObserver, run_config_reload_supervisor,
    run_config_reload_supervisor_with_observers, run_config_reload_worker,
    run_config_reload_worker_with_observer,
};

/// Namespaced runtime handle for cross-process config synchronization.
///
/// This type is the product-facing boundary for config sync. It keeps the
/// namespace, runtime identity, backend notifier, publish helper, and subscription
/// worker wiring together so product crates only provide their authoritative
/// reload callback.
#[derive(Clone)]
pub struct ConfigSyncRuntime {
    namespace: ReverseDns,
    runtime_id: String,
    notifier: Option<SharedConfigChangeNotifier>,
}

impl ConfigSyncRuntime {
    /// Creates an enabled runtime from the product's reverse-DNS namespace, a runtime ID, and a
    /// notifier.
    #[must_use]
    pub fn new(
        namespace: ReverseDns,
        runtime_id: impl Into<String>,
        notifier: impl Into<SharedConfigChangeNotifier>,
    ) -> Self {
        Self {
            namespace,
            runtime_id: runtime_id.into(),
            notifier: Some(notifier.into()),
        }
    }

    /// Creates a disabled runtime with a generated runtime ID.
    #[must_use]
    pub fn disabled(namespace: ReverseDns) -> Self {
        Self::disabled_with_runtime_id(
            namespace,
            aster_forge_utils::id::RuntimeId::generate().to_string(),
        )
    }

    /// Creates a disabled runtime with an explicit runtime ID.
    #[must_use]
    pub fn disabled_with_runtime_id(namespace: ReverseDns, runtime_id: impl Into<String>) -> Self {
        Self {
            namespace,
            runtime_id: runtime_id.into(),
            notifier: None,
        }
    }

    /// Creates a disabled runtime for tests and single-process defaults.
    #[must_use]
    pub fn disabled_for_test(namespace: ReverseDns) -> Self {
        Self::disabled_with_runtime_id(namespace, "test-runtime")
    }

    /// Creates an enabled runtime from an explicit notifier for tests.
    #[must_use]
    pub fn with_notifier_for_test(
        namespace: ReverseDns,
        runtime_id: impl Into<String>,
        notifier: impl Into<SharedConfigChangeNotifier>,
    ) -> Self {
        Self::new(namespace, runtime_id, notifier)
    }

    /// Returns the product namespace this runtime accepts and publishes.
    #[must_use]
    pub const fn namespace(&self) -> &ReverseDns {
        &self.namespace
    }

    /// Returns the process runtime ID.
    #[must_use]
    pub fn runtime_id(&self) -> &str {
        &self.runtime_id
    }

    /// Returns the configured notifier, if cross-process sync is enabled.
    #[must_use]
    pub fn notifier(&self) -> Option<&SharedConfigChangeNotifier> {
        self.notifier.as_ref()
    }

    /// Returns whether config sync is enabled.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.notifier.is_some()
    }

    /// Converts this runtime into the reload-worker filter configuration.
    #[must_use]
    pub fn worker_config(&self) -> ConfigReloadWorkerConfig {
        ConfigReloadWorkerConfig::new(self.namespace.clone(), self.runtime_id())
    }

    /// Publishes a reload hint after a local config mutation.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`](crate::ConfigCoreError) when publishing, subscription,
    /// reconciliation, or reload handling fails.
    pub async fn publish_reload(
        &self,
        keys: impl IntoIterator<Item = impl Into<String>>,
        source: ConfigNotificationSource,
    ) -> Result<()> {
        let Some(notifier) = self.notifier() else {
            return Ok(());
        };

        notifier
            .publish_reload(ConfigReloadMessage::new(
                self.namespace.clone(),
                self.runtime_id(),
                keys,
                source,
            ))
            .await
    }

    /// Runs this runtime's reload subscription worker until shutdown.
    ///
    /// Disabled runtimes simply wait for shutdown, which lets callers spawn the
    /// same task unconditionally if that is more convenient.
    /// Failed reload hints are coalesced and retried without requiring another
    /// notification. Callbacks must tolerate repeated reads and cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`](crate::ConfigCoreError) when publishing, subscription,
    /// reconciliation, or reload handling fails.
    pub async fn run_reload_subscription<F, Fut>(
        &self,
        shutdown: CancellationToken,
        reload: F,
    ) -> Result<()>
    where
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let Some(notifier) = self.notifier().cloned() else {
            shutdown.cancelled().await;
            return Ok(());
        };
        run_config_reload_worker(notifier, self.worker_config(), shutdown, reload).await
    }

    /// Runs this runtime's reload subscription worker and reports observations.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`](crate::ConfigCoreError) when publishing, subscription,
    /// reconciliation, or reload handling fails.
    pub async fn run_reload_subscription_with_observer<F, Fut>(
        &self,
        shutdown: CancellationToken,
        reload: F,
        observer: Option<&dyn ConfigReloadObserver>,
    ) -> Result<()>
    where
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let Some(notifier) = self.notifier().cloned() else {
            shutdown.cancelled().await;
            return Ok(());
        };
        run_config_reload_worker_with_observer(
            notifier,
            self.worker_config(),
            shutdown,
            reload,
            observer,
        )
        .await
    }

    /// Runs a reconnecting subscription with an authoritative reconcile callback.
    ///
    /// `reconcile` runs after each successful subscription. Product code should
    /// reload its full snapshot and invalidate all derived configuration caches.
    /// Failed reload or reconcile callbacks schedule a bounded reconcile retry,
    /// even while the transport stays connected. Shutdown drops in-flight
    /// callbacks, so reconciliation must be safe to cancel and repeat.
    ///
    /// `check` names the store the callbacks load from and the cache they load into. The two are
    /// compared after waits of at most [`CONFIG_CHECK_INTERVAL`](super::CONFIG_CHECK_INTERVAL),
    /// and `reload` is called with the keys that differ, so a change whose notification was lost
    /// is applied within that time plus the read and the reload. A failed read calls neither
    /// callback; the check is retried with backoff. See
    /// [`run_config_reload_supervisor`]. A disabled runtime never reads the store.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`](crate::ConfigCoreError) when publishing, subscription,
    /// reconciliation, or reload handling fails.
    pub async fn run_reload_subscription_with_reconcile<R, RFut, F, Fut>(
        &self,
        shutdown: CancellationToken,
        check: ConfigCheck<'_>,
        reconcile: R,
        reload: F,
    ) -> Result<()>
    where
        R: FnMut() -> RFut,
        RFut: Future<Output = Result<()>>,
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let Some(notifier) = self.notifier().cloned() else {
            shutdown.cancelled().await;
            return Ok(());
        };
        run_config_reload_supervisor(
            notifier,
            self.worker_config(),
            shutdown,
            check,
            reconcile,
            reload,
        )
        .await
    }

    /// Runs a reconnecting subscription and reports reload and connection observations.
    ///
    /// Otherwise as [`Self::run_reload_subscription_with_reconcile`].
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`](crate::ConfigCoreError) when publishing, subscription,
    /// reconciliation, or reload handling fails.
    pub async fn run_reload_subscription_with_reconcile_and_observers<R, RFut, F, Fut>(
        &self,
        shutdown: CancellationToken,
        check: ConfigCheck<'_>,
        reconcile: R,
        reload: F,
        reload_observer: Option<&dyn ConfigReloadObserver>,
        connection_observer: Option<&dyn ConfigSyncConnectionObserver>,
    ) -> Result<()>
    where
        R: FnMut() -> RFut,
        RFut: Future<Output = Result<()>>,
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let Some(notifier) = self.notifier().cloned() else {
            shutdown.cancelled().await;
            return Ok(());
        };
        run_config_reload_supervisor_with_observers(
            notifier,
            self.worker_config(),
            shutdown,
            check,
            reconcile,
            reload,
            reload_observer,
            connection_observer,
        )
        .await
    }
}
