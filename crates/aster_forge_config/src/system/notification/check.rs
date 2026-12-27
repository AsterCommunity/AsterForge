//! The periodic check of the stored configuration (#455): a committed change whose notification
//! never arrived is found by comparing the table with this process's cache.

use std::future::Future;
use std::time::{Duration, Instant};

use aster_forge_logging::FailureEdge;
use tokio::time::Instant as CheckInstant;

use crate::{
    Result,
    system::{AsyncConfigStore, runtime::CheckedCache},
};

use super::message::{ConfigReloadDecision, ConfigReloadMessage, ConfigReloadWorkerConfig};
use super::supervisor::{
    ConfigReloadObserver, ConfigReloadReconnectPolicy, ConfigReloadSource, ConfigReloadStatus,
    PERIODIC_CHECK, observe_config_reload, report_reload_failure, report_reload_success,
};

/// The longest wait between two periodic checks of a config-sync subscription ([`ConfigCheck`]).
/// While the store is readable and the subscription is not busy with another callback, a
/// committed change whose notification was lost is applied within this time plus the check's
/// read and the reload.
///
/// Each wait is 80% to 100% of it, so instances do not read in step.
pub const CONFIG_CHECK_INTERVAL: Duration = Duration::from_mins(3);

/// What the periodic check of a config-sync subscription compares: the stored rows and the cache
/// this process reads its configuration from.
///
/// A key counts as changed when
/// [`SyncRuntimeConfig::replace`](crate::system::SyncRuntimeConfig::replace) with the stored rows
/// would report it. So a change that waits for a restart does not count, and neither does a row where only
/// `updated_at` or `updated_by` moved.
#[derive(Clone, Copy)]
pub struct ConfigCheck<'a> {
    /// The store the callbacks load from, connected to the writer: a lagging replica hides a
    /// committed change.
    pub store: &'a dyn AsyncConfigStore,
    /// The cache the callbacks load into, with every stored row as it is. A cache that leaves rows
    /// out or changes them differs at every check, and is reloaded each time. Any registry's
    /// [`SyncRuntimeConfig`](crate::system::SyncRuntimeConfig), alone or behind the product's
    /// `Arc` (`&Arc<SyncRuntimeConfig<R>>` coerces to this field): the check compares rows and
    /// reads no setting.
    pub cache: &'a dyn CheckedCache,
}

/// When the next check runs. It keeps no rows: each check compares the table with the cache as it
/// is now, so whatever made the cache stale, the next check finds it.
pub(super) struct PeriodicCheck<'a> {
    check: ConfigCheck<'a>,
    next: CheckInstant,
    /// Reads that failed in a row.
    failed_reads: u32,
}

impl<'a> PeriodicCheck<'a> {
    pub(super) fn new(check: ConfigCheck<'a>) -> Self {
        Self {
            check,
            next: next_check(),
            failed_reads: 0,
        }
    }

    /// Ends when the next check is due.
    pub(super) async fn due(&self) {
        tokio::time::sleep_until(self.next).await;
    }

    /// Compares once and calls `reload` with the keys that differ, if any.
    ///
    /// A failed read is reported here and only the check is retried, after `policy`'s delay:
    /// nothing was missed or half applied, and a product's full reconcile can be expensive or
    /// disruptive while its database is failing.
    ///
    /// # Errors
    ///
    /// The `reload` callback's error: what it left undone needs the full reconcile.
    pub(super) async fn run<F, Fut>(
        &mut self,
        config: &ConfigReloadWorkerConfig,
        reload: &mut F,
        observer: Option<&dyn ConfigReloadObserver>,
        edge: &FailureEdge,
        policy: ConfigReloadReconnectPolicy,
    ) -> Result<()>
    where
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let check = self.check;
        let rows = match check.store.load_all().await {
            Ok(rows) => rows,
            Err(error) => {
                report_reload_failure(edge, &error, PERIODIC_CHECK);
                self.failed_reads = self.failed_reads.saturating_add(1);
                self.next = due_after(
                    policy
                        .reconnect_delay(self.failed_reads)
                        .max(Duration::from_millis(1)),
                );
                return Ok(());
            }
        };
        self.failed_reads = 0;
        let keys = check.cache.changed_keys(rows);
        let result = if keys.is_empty() {
            Ok(())
        } else {
            reload_changed(config, keys, reload, observer).await
        };
        // Counted from the end: a read slower than the interval must not make the next check due
        // at once, ahead of the notifications.
        self.next = next_check();
        if result.is_ok() {
            // No retry is pending while a check runs, so only failed reads can have opened a run.
            report_reload_success(edge);
        }
        result
    }
}

async fn reload_changed<F, Fut>(
    config: &ConfigReloadWorkerConfig,
    keys: Vec<String>,
    reload: &mut F,
    observer: Option<&dyn ConfigReloadObserver>,
) -> Result<()>
where
    F: FnMut(ConfigReloadMessage) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let changed_keys = keys.len();
    let started = Instant::now();
    let result = reload(ConfigReloadMessage::new(
        config.namespace.clone(),
        config.runtime_id.clone(),
        keys,
    ))
    .await;
    observe_config_reload(
        observer,
        ConfigReloadSource::PeriodicCheck,
        ConfigReloadDecision::Reloaded,
        ConfigReloadStatus::of(&result),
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

fn next_check() -> CheckInstant {
    due_after(aster_forge_utils::backoff::randomized_jitter(
        CONFIG_CHECK_INTERVAL,
        80,
        100,
    ))
}

/// The instant `delay` from now. Every delay here is bounded by a constant (the reconnect
/// policy's 30 s cap, [`CONFIG_CHECK_INTERVAL`]), so only a clock at the end of its range has no
/// such instant; the wait then ends at once instead of panicking.
pub(super) fn due_after(delay: Duration) -> CheckInstant {
    let now = CheckInstant::now();
    now.checked_add(delay).unwrap_or(now)
}
