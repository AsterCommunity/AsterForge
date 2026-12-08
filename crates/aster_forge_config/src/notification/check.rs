//! The periodic check of the stored configuration (#455): a committed change whose notification
//! never arrived is found by comparing the table with this process's cache.

use std::future::Future;
use std::time::{Duration, Instant};

use tokio::time::Instant as CheckInstant;

use crate::{AsyncConfigStore, Result, SyncRuntimeConfig};

use super::message::{
    ConfigNotificationSource, ConfigReloadDecision, ConfigReloadMessage, ConfigReloadWorkerConfig,
};
use super::supervisor::{ConfigReloadObserver, PERIODIC_CHECK, observe_config_reload};

/// The longest wait between two periodic checks of a config-sync subscription ([`ConfigCheck`]).
/// While the store is readable and the subscription is not busy with another callback, a
/// committed change whose notification was lost is applied within this time plus the check's
/// read and the reload.
///
/// Each wait is 80% to 100% of it, so instances do not read in step.
pub const CONFIG_CHECK_INTERVAL: Duration = Duration::from_mins(1);

/// What the periodic check of a config-sync subscription compares: the stored rows and the cache
/// this process reads its configuration from.
///
/// A key counts as changed when [`SyncRuntimeConfig::replace`] with the stored rows would report
/// it. So a change that waits for a restart does not count, and neither does a row where only
/// `updated_at` or `updated_by` moved.
#[derive(Clone, Copy)]
pub struct ConfigCheck<'a> {
    /// The store the callbacks load from, connected to the writer: a lagging replica hides a
    /// committed change.
    pub store: &'a dyn AsyncConfigStore,
    /// The cache the callbacks load into, with every stored row as it is. A cache that leaves rows
    /// out or changes them differs at every check, and is reloaded each time.
    pub cache: &'a SyncRuntimeConfig,
}

/// When the next check runs. It keeps no rows: each check compares the table with the cache as it
/// is now, so whatever made the cache stale, the next check finds it.
pub(super) struct PeriodicCheck<'a> {
    check: Option<ConfigCheck<'a>>,
    next: CheckInstant,
}

impl<'a> PeriodicCheck<'a> {
    pub(super) fn new(check: Option<ConfigCheck<'a>>) -> Self {
        Self {
            check,
            next: next_check(),
        }
    }

    /// Ends when the next check is due; never without a [`ConfigCheck`].
    pub(super) async fn due(&self) {
        if self.check.is_some() {
            tokio::time::sleep_until(self.next).await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    /// Compares once and calls `reload` with the keys that differ, if any.
    pub(super) async fn run<F, Fut>(
        &mut self,
        config: &ConfigReloadWorkerConfig,
        reload: &mut F,
        observer: Option<&dyn ConfigReloadObserver>,
    ) -> Result<()>
    where
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let result = match self.check {
            Some(check) => check.run(config, reload, observer).await,
            None => Ok(()),
        };
        // Counted from the end: a read slower than the interval must not make the next check due
        // at once, ahead of the notifications.
        self.next = next_check();
        result
    }
}

impl ConfigCheck<'_> {
    async fn run<F, Fut>(
        self,
        config: &ConfigReloadWorkerConfig,
        reload: &mut F,
        observer: Option<&dyn ConfigReloadObserver>,
    ) -> Result<()>
    where
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let keys = self.cache.changed_keys(self.store.load_all().await?);
        if keys.is_empty() {
            return Ok(());
        }
        let changed_keys = keys.len();
        let started = Instant::now();
        let result = reload(ConfigReloadMessage::new(
            config.namespace.clone(),
            config.runtime_id.as_str(),
            keys,
            ConfigNotificationSource::Other(PERIODIC_CHECK.to_string()),
        ))
        .await;
        observe_config_reload(
            observer,
            PERIODIC_CHECK,
            ConfigReloadDecision::Reloaded,
            if result.is_ok() { "ok" } else { "error" },
            changed_keys,
            started,
        );
        result?;
        aster_forge_logging::debug!(
            changed_keys,
            "runtime config reloaded after the periodic check found a change"
        );
        Ok(())
    }
}

fn next_check() -> CheckInstant {
    CheckInstant::now()
        + aster_forge_utils::backoff::randomized_jitter(CONFIG_CHECK_INTERVAL, 80, 100)
}
