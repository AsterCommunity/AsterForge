//! In-process runtime configuration snapshots.
//!
//! Runtime configuration is read often and updated rarely. This module keeps a
//! cloneable snapshot behind a lock, applies single-key changes and computes reload
//! diffs. Settings are read with [`ConfigKey::read`](crate::system::ConfigKey::read), usually in
//! a [`DerivedConfig`] build function.

use std::collections::{BTreeSet, HashMap};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{
    Arc, RwLock as StdRwLock, RwLockReadGuard as StdRwLockReadGuard,
    RwLockWriteGuard as StdRwLockWriteGuard,
};

use async_trait::async_trait;

use crate::{Result, system::SystemConfigEntry};

use super::registry::{ConfigValueLookup, Seal};

mod derived;
mod read;

pub use derived::DerivedConfig;
pub use read::ConfigReadError;

/// The rows a [`ConfigCheck`](crate::system::ConfigCheck) compares with the process's cache,
/// implemented by `SystemConfigStore` (feature `store`).
#[async_trait]
pub trait AsyncConfigStore: Send + Sync {
    /// Loads every configuration row visible to this process.
    async fn load_all(&self) -> Result<Vec<SystemConfigEntry>>;
}

/// Immutable snapshot of the stored rows of the registry `R` (its marker type, #613), used by
/// synchronous runtime caches. Typed values are read with the registry's keys
/// ([`ConfigKey::read`](crate::system::ConfigKey::read)).
pub struct SyncConfigSnapshot<R> {
    values: HashMap<String, SystemConfigEntry>,
    registry: PhantomData<fn() -> R>,
}

impl<R> Clone for SyncConfigSnapshot<R> {
    fn clone(&self) -> Self {
        Self {
            values: self.values.clone(),
            registry: PhantomData,
        }
    }
}

impl<R> Default for SyncConfigSnapshot<R> {
    fn default() -> Self {
        Self {
            values: HashMap::new(),
            registry: PhantomData,
        }
    }
}

impl<R> PartialEq for SyncConfigSnapshot<R> {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}

impl<R> Eq for SyncConfigSnapshot<R> {}

impl<R> std::fmt::Debug for SyncConfigSnapshot<R> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SyncConfigSnapshot")
            .field("values", &self.values)
            .finish()
    }
}

impl<R> SyncConfigSnapshot<R> {
    /// Creates a snapshot from stored rows, keyed by config key.
    #[must_use]
    pub fn from_configs(configs: Vec<SystemConfigEntry>) -> Self {
        Self {
            values: configs
                .into_iter()
                .map(|config| (config.key.clone(), config))
                .collect(),
            registry: PhantomData,
        }
    }

    /// The storage string for `key`: the input of a typed read, never a read of its own.
    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(|config| config.value.as_str())
    }
}

impl<R> ConfigValueLookup<R> for SyncConfigSnapshot<R> {
    fn stored_value(&self, key: &str, _: Seal) -> Option<String> {
        self.get(key).map(ToOwned::to_owned)
    }
}

/// A [`SyncRuntimeConfig`] that holds the rows a starting instance loaded, from
/// [`SyncRuntimeConfig::load_at_startup`]: the only way to build a [`DerivedConfig`], so that
/// every derived value starts from the stored rows and a stored value that does not parse refuses
/// startup. It cannot be made outside this crate.
///
/// Build every derived value from it, then keep the cache with [`Self::into_config`]:
///
/// ```
/// use aster_forge_config::system::{ConfigReadError, DerivedConfig, SyncRuntimeConfig};
/// use aster_forge_utils::setting::Switch;
///
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [Settings];
/// }
/// aster_forge_config::define_config_group! {
///     group Settings: ConfigGroup<Product>;
///     const SIGNUP_OPEN: Switch = ("signup_open", || Switch::from(false));
/// }
///
/// # fn rows() -> Vec<aster_forge_config::system::SystemConfigEntry> { Vec::new() }
/// # fn main() -> Result<(), ConfigReadError> {
/// let loaded = SyncRuntimeConfig::<Product>::load_at_startup(rows());
/// let signup_open = DerivedConfig::new(&loaded, |values| {
///     Ok::<_, ConfigReadError>(SIGNUP_OPEN.read(values)?.get())
/// })?;
/// let values = loaded.into_config();
/// # assert!(!*signup_open.get());
/// # drop(values);
/// # Ok(())
/// # }
/// ```
///
/// It is made only by [`SyncRuntimeConfig::load_at_startup`]:
///
/// ```compile_fail,E0451
/// let config =
///     aster_forge_config::system::SyncRuntimeConfig::<()>::load_at_startup(Vec::new()).into_config();
/// let loaded = aster_forge_config::system::Loaded { config, ..todo!() };
/// ```
#[derive(Debug)]
pub struct Loaded<R> {
    config: std::sync::Arc<SyncRuntimeConfig<R>>,
}

impl<R> Loaded<R> {
    /// The cache, for [`DerivedConfig::new`].
    pub(crate) const fn config(&self) -> &std::sync::Arc<SyncRuntimeConfig<R>> {
        &self.config
    }

    /// The cache, to keep and to [`replace`](SyncRuntimeConfig::replace) on every later load,
    /// once the derived values are built.
    #[must_use]
    pub fn into_config(self) -> std::sync::Arc<SyncRuntimeConfig<R>> {
        self.config
    }
}

/// Description of one change applied to a runtime snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeConfigChange {
    /// Key was inserted or changed. A row where only bookkeeping moved (`updated_at`,
    /// `updated_by`) is stored without a change.
    Upserted(SystemConfigEntry),
    /// Key was removed.
    Removed(String),
}

/// Synchronous runtime configuration cache.
///
/// This type is intended for hot read paths where configuration is loaded from
/// storage asynchronously at the boundary, but request handlers, middleware,
/// policy builders, and task registries need cheap synchronous reads from an
/// in-memory snapshot. A value computed from several keys on every request belongs in a
/// [`DerivedConfig`].
///
/// The only way to make one is [`Self::load_at_startup`], which a test uses with no rows
/// (`SyncRuntimeConfig::load_at_startup(Vec::new()).into_config()`): there is no empty cache
/// that skipped the startup load.
///
/// `R` is the marker type of the registry whose rows it holds (#613): only that registry's keys
/// read it. A product names its cache once, `type RuntimeConfig = SyncRuntimeConfig<Product>;`.
pub struct SyncRuntimeConfig<R> {
    snapshot: StdRwLock<SyncConfigSnapshot<R>>,
    /// Counts the changes; moved only while `snapshot` is locked for writing.
    revision: AtomicU64,
}

impl<R> std::fmt::Debug for SyncRuntimeConfig<R> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SyncRuntimeConfig")
            .field("snapshot", &self.snapshot)
            .field("revision", &self.revision)
            .finish()
    }
}

impl<R> SyncRuntimeConfig<R> {
    /// An empty cache, for [`Self::load_at_startup`].
    pub(crate) fn new() -> Self {
        Self {
            snapshot: StdRwLock::new(SyncConfigSnapshot::default()),
            revision: AtomicU64::new(0),
        }
    }

    /// The cache holding the rows a starting instance loaded, and the proof that it was loaded:
    /// [`DerivedConfig::new`] takes the proof, so every derived value is first built from the
    /// stored rows, where a stored value that does not parse refuses startup. Later loads are
    /// [`replace`](Self::replace) on [`Loaded::into_config`]'s cache, which need no proof.
    #[must_use]
    pub fn load_at_startup(configs: Vec<SystemConfigEntry>) -> Loaded<R> {
        let config = Self::new();
        config.replace(configs);
        Loaded {
            config: std::sync::Arc::new(config),
        }
    }

    /// Replaces the snapshot from a full record list and returns the diff.
    ///
    /// Restart-only rows keep their in-process record when the key already
    /// exists (value and flags stay until restart), mirroring [`Self::apply`];
    /// the diff does not report those keys as changed. Removals are applied
    /// immediately, matching [`Self::remove`].
    pub fn replace(&self, configs: Vec<SystemConfigEntry>) -> Vec<RuntimeConfigChange> {
        let mut next = SyncConfigSnapshot::from_configs(configs);
        let mut guard = self.write_snapshot();
        let restart_required = preserve_restart_only_records(&guard.values, &mut next.values);
        let changes = diff_sync_snapshots(&guard, &next);
        *guard = next;
        if !changes.is_empty() {
            self.next_revision();
        }
        drop(guard);
        log_replaced(&changes, restart_required);
        changes
    }

    /// A copy of every cached row, for tests that compare the cache with the stored rows
    /// (feature `test-support`). It is not a read: a setting is read with
    /// [`ConfigKey::read`](crate::system::ConfigKey::read), and a derived value's build gets its
    /// snapshot from [`DerivedConfig`] (#613). A production build cannot reach it: the feature
    /// enables `aster_forge_db/test-support`, whose build script fails a release-profile build.
    #[cfg(any(test, feature = "test-support"))]
    pub fn snapshot(&self) -> SyncConfigSnapshot<R> {
        self.read_snapshot().clone()
    }

    /// Applies one row to the snapshot.
    ///
    /// If the incoming row requires restart and the key already exists, the
    /// update is ignored to preserve the in-process value until restart.
    pub fn apply(&self, config: SystemConfigEntry) -> Option<RuntimeConfigChange> {
        let mut guard = self.write_snapshot();
        let key = config.key.clone();
        if config.requires_restart && guard.values.contains_key(&key) {
            let applied = if config_changed(guard.values.get(&key), &config) {
                Applied::HeldUntilRestart
            } else {
                Applied::Unchanged
            };
            drop(guard);
            log_applied(&key, applied);
            return None;
        }

        let changed = config_changed(guard.values.get(&key), &config);
        guard.values.insert(key.clone(), config.clone());
        if changed {
            self.next_revision();
        }
        drop(guard);
        log_applied(
            &key,
            if changed {
                Applied::Changed
            } else {
                Applied::Unchanged
            },
        );
        changed.then_some(RuntimeConfigChange::Upserted(config))
    }

    /// Removes one key from the snapshot.
    pub fn remove(&self, key: &str) -> Option<RuntimeConfigChange> {
        let mut guard = self.write_snapshot();
        guard.values.remove(key)?;
        self.next_revision();
        Some(RuntimeConfigChange::Removed(key.to_string()))
    }

    /// Moves with every change the writes report; a write's change is visible once it returned.
    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Called with the write lock held.
    fn next_revision(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    /// A cloned snapshot and the revision it belongs to: the lock keeps a write from coming
    /// between the two.
    fn versioned_snapshot(&self) -> (u64, SyncConfigSnapshot<R>) {
        let guard = self.read_snapshot();
        (self.revision(), guard.clone())
    }

    fn read_snapshot(&self) -> StdRwLockReadGuard<'_, SyncConfigSnapshot<R>> {
        match self.snapshot.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn write_snapshot(&self) -> StdRwLockWriteGuard<'_, SyncConfigSnapshot<R>> {
        match self.snapshot.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

fn preserve_restart_only_records(
    previous: &HashMap<String, SystemConfigEntry>,
    next: &mut HashMap<String, SystemConfigEntry>,
) -> Vec<String> {
    let mut held = Vec::new();
    #[expect(
        clippy::iter_over_hash_type,
        reason = "each key is decided on its own, whatever the order; `log_replaced` sorts the held keys before it logs them"
    )]
    for (key, incoming) in next.iter_mut() {
        if !incoming.requires_restart {
            continue;
        }
        if let Some(existing) = previous.get(key) {
            if config_changed(Some(existing), incoming) {
                held.push(key.clone());
            }
            *incoming = existing.clone();
        }
    }
    held
}

/// A full replacement's decision: how many keys changed and how many changes wait for a restart
/// at DEBUG, each changed key's name at TRACE, the held keys in key order. Never a value.
fn log_replaced(changes: &[RuntimeConfigChange], mut restart_required: Vec<String>) {
    restart_required.sort_unstable();
    for key in &restart_required {
        aster_forge_logging::trace!(key = %key, "runtime config change held until restart");
    }
    for change in changes {
        let key = match change {
            RuntimeConfigChange::Upserted(config) => config.key.as_str(),
            RuntimeConfigChange::Removed(key) => key.as_str(),
        };
        aster_forge_logging::trace!(key, "runtime config key changed");
    }
    aster_forge_logging::debug!(
        changed = changes.len(),
        restart_required = restart_required.len(),
        "runtime config replaced"
    );
}

/// What a single-key `apply` did with the key.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Applied {
    Changed,
    Unchanged,
    /// The change waits for a restart.
    HeldUntilRestart,
}

/// A single-key `apply`'s decision: whether the key changed, or its change waits for a restart, at DEBUG,
/// and the key's name at TRACE. Never the value.
fn log_applied(key: &str, applied: Applied) {
    let changed = applied == Applied::Changed;
    let restart_required = applied == Applied::HeldUntilRestart;
    aster_forge_logging::debug!(changed, restart_required, "runtime config entry applied");
    aster_forge_logging::trace!(key = %key, "runtime config entry applied to key");
}

/// Whether storing `next` changes what readers see: a new key, or a row that differs in more
/// than bookkeeping (`updated_at` and `updated_by`, which a write moves without changing the
/// configuration).
fn config_changed(previous: Option<&SystemConfigEntry>, next: &SystemConfigEntry) -> bool {
    previous.is_none_or(|previous| {
        SystemConfigEntry {
            updated_at: previous.updated_at,
            updated_by: previous.updated_by,
            ..next.clone()
        } != *previous
    })
}

fn diff_sync_snapshots<R>(
    previous: &SyncConfigSnapshot<R>,
    next: &SyncConfigSnapshot<R>,
) -> Vec<RuntimeConfigChange> {
    let mut keys = BTreeSet::new();
    keys.extend(previous.values.keys().map(String::as_str));
    keys.extend(next.values.keys().map(String::as_str));
    let mut changes = Vec::new();
    for key in keys {
        match (previous.values.get(key), next.values.get(key)) {
            (Some(old), Some(new)) if !config_changed(Some(old), new) => {}
            (_, Some(new)) => changes.push(RuntimeConfigChange::Upserted(new.clone())),
            (Some(_), None) => changes.push(RuntimeConfigChange::Removed(key.to_string())),
            (None, None) => {}
        }
    }
    changes
}

/// A cache a [`ConfigCheck`](crate::system::ConfigCheck) compares with the stored rows: a
/// [`SyncRuntimeConfig`] of any registry (or an `Arc` of one), as the check reads no setting.
/// Public in this private module, so it can be the check's field type, but no code outside this
/// crate can name it or implement it.
pub trait CheckedCache: Sync {
    /// The keys [`SyncRuntimeConfig::replace`] with `configs` would report, sorted. Changes
    /// nothing.
    #[doc(hidden)]
    fn changed_keys(&self, configs: Vec<SystemConfigEntry>) -> Vec<String>;
}

impl<R> CheckedCache for SyncRuntimeConfig<R> {
    fn changed_keys(&self, configs: Vec<SystemConfigEntry>) -> Vec<String> {
        let mut next = SyncConfigSnapshot::<R>::from_configs(configs);
        let guard = self.read_snapshot();
        preserve_restart_only_records(&guard.values, &mut next.values);
        diff_sync_snapshots(&guard, &next)
            .into_iter()
            .map(|change| match change {
                RuntimeConfigChange::Upserted(config) => config.key,
                RuntimeConfigChange::Removed(key) => key,
            })
            .collect()
    }
}

/// A product's runtime cache is kept behind an `Arc` (`RuntimeConfig::values() ->
/// &Arc<SyncRuntimeConfig<R>>`), so `&Arc<SyncRuntimeConfig<R>>` is itself a
/// [`CheckedCache`] for [`ConfigCheck::cache`](crate::system::ConfigCheck).
impl<R> CheckedCache for Arc<SyncRuntimeConfig<R>> {
    fn changed_keys(&self, configs: Vec<SystemConfigEntry>) -> Vec<String> {
        (**self).changed_keys(configs)
    }
}

impl<R> ConfigValueLookup<R> for SyncRuntimeConfig<R> {
    fn stored_value(&self, key: &str, _: Seal) -> Option<String> {
        self.read_snapshot().get(key).map(ToOwned::to_owned)
    }
}

/// The product's cache is held as `&Arc<SyncRuntimeConfig<R>>`, so a typed read takes that lookup
/// directly without `.as_ref()` (#975).
impl<R> ConfigValueLookup<R> for Arc<SyncRuntimeConfig<R>> {
    fn stored_value(&self, key: &str, seal: Seal) -> Option<String> {
        (**self).stored_value(key, seal)
    }
}

#[cfg(test)]
mod tests;
