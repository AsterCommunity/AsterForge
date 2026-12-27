use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use std::future::Future;

use crate::Result;

use super::check::ConfigCheck;
use super::message::{ConfigReloadMessage, ConfigReloadWorkerConfig};
use super::notifier::SharedConfigChangeNotifier;
use super::supervisor::{ConfigReloadSubscription, default_config_reload_reconnect_policy};

/// Namespaced runtime handle for cross-process config synchronization.
///
/// This type is the product-facing boundary for config sync. It keeps the
/// namespace, runtime identity, backend notifier, publish helper, and subscription
/// worker wiring together so product crates only provide their authoritative
/// reload callback.
#[derive(Clone)]
pub struct ConfigSyncRuntime {
    namespace: ReverseDns,
    runtime_id: RuntimeId,
    notifier: Option<SharedConfigChangeNotifier>,
}

impl ConfigSyncRuntime {
    /// An enabled runtime: the product's reverse-DNS namespace, the process's runtime id (the one
    /// it generated once at startup) and a notifier. Tests pass a [`RuntimeId::generate`] and an
    /// `InMemoryConfigNotifier`.
    #[must_use]
    pub fn new(
        namespace: ReverseDns,
        runtime_id: RuntimeId,
        notifier: impl Into<SharedConfigChangeNotifier>,
    ) -> Self {
        Self {
            namespace,
            runtime_id,
            notifier: Some(notifier.into()),
        }
    }

    /// A disabled runtime (single-instance deployments, and tests): publishing does nothing and
    /// the subscription waits for shutdown.
    #[must_use]
    pub const fn disabled(namespace: ReverseDns, runtime_id: RuntimeId) -> Self {
        Self {
            namespace,
            runtime_id,
            notifier: None,
        }
    }

    /// A disabled runtime for a test that only names its product namespace: same as [`Self::disabled`]
    /// with a generated [`RuntimeId`] (#987). Production code names its one process runtime id
    /// through [`Self::disabled`] (or builds the runtime with
    /// [`build_config_sync_runtime`](super::build_config_sync_runtime)).
    #[cfg(any(test, feature = "test-support-notification"))]
    #[must_use]
    pub fn disabled_for(namespace: ReverseDns) -> Self {
        Self::disabled(namespace, RuntimeId::generate())
    }

    /// Returns the product namespace this runtime accepts and publishes.
    #[must_use]
    pub const fn namespace(&self) -> &ReverseDns {
        &self.namespace
    }

    /// The process's runtime id.
    #[must_use]
    pub const fn runtime_id(&self) -> &RuntimeId {
        &self.runtime_id
    }

    /// Returns the configured notifier, if cross-process sync is enabled.
    pub(crate) fn notifier(&self) -> Option<&SharedConfigChangeNotifier> {
        self.notifier.as_ref()
    }

    /// Returns whether config sync is enabled.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.notifier.is_some()
    }

    /// The reload subscription's filter: this runtime's namespace and id.
    pub(super) fn worker_config(&self) -> ConfigReloadWorkerConfig {
        ConfigReloadWorkerConfig {
            namespace: self.namespace.clone(),
            runtime_id: self.runtime_id.clone(),
        }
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
    ) -> Result<()> {
        let Some(notifier) = self.notifier() else {
            return Ok(());
        };

        notifier
            .publish_reload(ConfigReloadMessage::new(
                self.namespace.clone(),
                self.runtime_id.clone(),
                keys,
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
    /// aster_forge_config::define_config_registry! {
    ///     static REGISTRY: ConfigRegistry<Product> = [];
    /// }
    ///
    /// async fn sync(
    ///     runtime: &ConfigSyncRuntime,
    ///     store: &dyn AsyncConfigStore,
    ///     cache: &SyncRuntimeConfig<Product>,
    ///     shutdown: CancellationToken,
    /// ) -> Result<()> {
    ///     // Loads every row into the cache; derived state follows what `replace` reports.
    ///     let load_all = || async move {
    ///         let _changed = cache.replace(store.load_all().await?);
    ///         Ok::<(), ConfigCoreError>(())
    ///     };
    ///     let reload_observer = |observation: ConfigReloadObservation| {
    ///         println!("{} {}", observation.source.as_label(), observation.status.as_label());
    ///     };
    ///     runtime
    ///         .reload_subscription(ConfigCheck { store, cache }, load_all, |_message| load_all())
    ///         .reload_observer(&reload_observer)
    ///         .run(shutdown)
    ///         .await
    /// }
    /// # fn main() {}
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
            default_config_reload_reconnect_policy(),
        )
    }
}
