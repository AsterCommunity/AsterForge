use aster_forge_utils::reverse_dns::ReverseDns;
use std::future::Future;

use crate::Result;

use super::check::ConfigCheck;
use super::message::{ConfigNotificationSource, ConfigReloadMessage, ConfigReloadWorkerConfig};
use super::notifier::SharedConfigChangeNotifier;
use super::supervisor::ConfigReloadSubscription;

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

    /// The reload subscription of this runtime, to run in a background task.
    ///
    /// `check` names the store the callbacks load from and the cache they load into; `reconcile`
    /// reloads the full snapshot after every (re)subscription and after a failed callback;
    /// `reload` handles a notification or a change the check found. All three are required, so a
    /// lost notification is repaired within [`CONFIG_CHECK_INTERVAL`](super::CONFIG_CHECK_INTERVAL)
    /// instead of staying until a restart. Observers are optional:
    ///
    /// ```no_run
    /// use aster_forge_config::system::{
    ///     AsyncConfigStore, ConfigCheck, ConfigReloadObservation, ConfigSyncRuntime,
    ///     SyncRuntimeConfig,
    /// };
    /// use aster_forge_config::{ConfigCoreError, Result};
    /// use tokio_util::sync::CancellationToken;
    ///
    /// async fn sync(
    ///     runtime: &ConfigSyncRuntime,
    ///     store: &dyn AsyncConfigStore,
    ///     cache: &SyncRuntimeConfig,
    ///     shutdown: CancellationToken,
    /// ) -> Result<()> {
    ///     // Loads every row into the cache; derived state follows what `replace` reports.
    ///     let load_all = || async move {
    ///         let _changed = cache.replace(store.load_all().await?);
    ///         Ok::<(), ConfigCoreError>(())
    ///     };
    ///     let reload_observer = |observation: ConfigReloadObservation| {
    ///         println!("{} {}", observation.source, observation.status);
    ///     };
    ///     runtime
    ///         .reload_subscription(ConfigCheck { store, cache }, load_all, |_message| load_all())
    ///         .reload_observer(&reload_observer)
    ///         .run(shutdown)
    ///         .await
    /// }
    /// ```
    ///
    /// A subscription without a check does not compile:
    ///
    /// ```compile_fail,E0061
    /// # use aster_forge_config::{Result, system::{ConfigSyncRuntime}};
    /// # async fn sync(runtime: &ConfigSyncRuntime) -> Result<()> {
    /// runtime
    ///     .reload_subscription(|| async { Ok(()) }, |_message| async { Ok(()) })
    ///     .run(tokio_util::sync::CancellationToken::new())
    ///     .await
    /// # }
    /// ```
    ///
    /// A disabled runtime's subscription waits for shutdown and never reads the store.
    pub fn reload_subscription<'a, R, RFut, F, Fut>(
        &self,
        check: ConfigCheck<'a>,
        reconcile: R,
        reload: F,
    ) -> ConfigReloadSubscription<'a, R, F>
    where
        R: FnMut() -> RFut,
        RFut: Future<Output = Result<()>>,
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        ConfigReloadSubscription::new(
            self.notifier().cloned(),
            self.worker_config(),
            check,
            reconcile,
            reload,
        )
    }
}
