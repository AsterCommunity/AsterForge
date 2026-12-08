//! The periodic check of the stored configuration (#455): a committed change whose notification
//! never arrived is found by comparing the table with what it held at the previous read.

use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;

use crate::runtime::diff_sync_snapshots;
use crate::{AsyncConfigStore, Result, RuntimeConfigChange, SyncConfigSnapshot};

/// The longest wait between two reads of the stored configuration by a config-sync subscription
/// with a store. While the store is readable, a committed change whose notification was lost is
/// applied within this time plus the read and the reload.
///
/// Each wait is 80% to 100% of it, so instances do not read in step.
pub const CONFIG_CHECK_INTERVAL: Duration = Duration::from_mins(1);

/// The stored configuration as the supervisor last read it.
///
/// Rows are compared with rows, not with the process's cache: a cache keeps restart-only values
/// until restart and would differ forever. A timestamp query would be smaller but unreliable: a
/// deletion leaves no row, and rows are dated by the writing process, whose clock may be behind.
pub(super) struct StoredConfig<'s> {
    store: Option<&'s dyn AsyncConfigStore>,
    /// What the callbacks have applied, or less: always read before the callback that applies it,
    /// so a change committed in between is found again. `None` until a reconcile succeeded.
    applied: Option<SyncConfigSnapshot>,
    next_check: Instant,
}

/// What a [`StoredConfig::check`] found.
pub(super) enum Stored {
    /// Nothing changed since the last applied read.
    Unchanged,
    /// These keys changed or were removed; the rows become the applied ones with
    /// [`StoredConfig::applied`].
    Changed(Vec<String>, SyncConfigSnapshot),
    /// No reconcile has succeeded yet, so there is nothing to compare with.
    NeverApplied,
}

impl<'s> StoredConfig<'s> {
    pub(super) fn new(store: Option<&'s dyn AsyncConfigStore>) -> Self {
        Self {
            store,
            applied: None,
            next_check: next_check(),
        }
    }

    /// Ends when the next check is due; never without a store.
    pub(super) async fn due(&self) {
        if self.store.is_some() {
            tokio::time::sleep_until(self.next_check).await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    /// Runs the product's full reconcile, remembering the rows it applied.
    pub(super) async fn reconcile<R, Fut>(&mut self, reconcile: &mut R) -> Result<()>
    where
        R: FnMut() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        self.next_check = next_check();
        let Some(store) = self.store else {
            return reconcile().await;
        };
        let rows = SyncConfigSnapshot::from_configs(store.load_all().await?);
        reconcile().await?;
        self.applied = Some(rows);
        Ok(())
    }

    /// Reads the stored rows and compares them with the applied ones.
    pub(super) async fn check(&mut self) -> Result<Stored> {
        self.next_check = next_check();
        let (Some(store), Some(applied)) = (self.store, &self.applied) else {
            return Ok(Stored::NeverApplied);
        };
        let rows = SyncConfigSnapshot::from_configs(store.load_all().await?);
        let keys = diff_sync_snapshots(applied, &rows)
            .into_iter()
            .map(|change| match change {
                RuntimeConfigChange::Upserted(entry) => entry.key,
                RuntimeConfigChange::Removed(key) => key,
            })
            .collect::<Vec<_>>();
        Ok(if keys.is_empty() {
            Stored::Unchanged
        } else {
            Stored::Changed(keys, rows)
        })
    }

    /// The product's reload applied `rows`.
    pub(super) fn applied(&mut self, rows: SyncConfigSnapshot) {
        self.applied = Some(rows);
    }
}

fn next_check() -> Instant {
    Instant::now() + aster_forge_utils::backoff::randomized_jitter(CONFIG_CHECK_INTERVAL, 80, 100)
}
