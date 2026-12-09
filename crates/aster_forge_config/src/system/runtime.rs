//! In-process runtime configuration snapshots.
//!
//! Runtime configuration is read often and updated rarely. This module keeps a
//! cloneable snapshot behind a lock, applies single-key changes, computes reload
//! diffs, and delegates persistence loading to a store trait implemented by
//! product crates.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{
    RwLock as StdRwLock, RwLockReadGuard as StdRwLockReadGuard,
    RwLockWriteGuard as StdRwLockWriteGuard,
};

use async_trait::async_trait;
use tokio::sync::{Mutex, RwLock};

use crate::{
    Result,
    system::{ConfigValueLookup, SystemConfigEntry},
};

mod derived;
mod read;

pub use derived::DerivedConfig;
pub use read::ConfigReadError;

/// Record type that can be stored in a runtime configuration snapshot.
///
/// Product crates can implement this trait for their database entity model when
/// they need the runtime cache to preserve product-only columns such as audit
/// metadata, timestamps, namespaces, or `SeaORM` enum wrappers. Forge only needs
/// a stable key, a storage string, and the restart boundary to provide common
/// snapshot behavior.
pub trait RuntimeConfigRecord: Clone + PartialEq {
    /// Returns the stable configuration key.
    fn config_key(&self) -> &str;

    /// Returns the storage string for this configuration row.
    fn config_value(&self) -> &str;

    /// Returns whether hot updates should be ignored after first load.
    fn config_requires_restart(&self) -> bool;

    /// Whether `self` says the same as `previous` to a reader: every field except bookkeeping
    /// that a write moves without changing the configuration (when and by whom it was last
    /// written). The caches report an `Upserted` change only when this is `false`.
    fn same_config_as(&self, previous: &Self) -> bool;
}

impl RuntimeConfigRecord for SystemConfigEntry {
    fn config_key(&self) -> &str {
        &self.key
    }

    fn config_value(&self) -> &str {
        &self.value
    }

    fn config_requires_restart(&self) -> bool {
        self.requires_restart
    }

    /// Everything but `updated_at` and `updated_by`.
    fn same_config_as(&self, previous: &Self) -> bool {
        Self {
            updated_at: previous.updated_at,
            updated_by: previous.updated_by,
            ..self.clone()
        } == *previous
    }
}

/// Trait implemented by product storage adapters that can load config rows for
/// [`AsyncRuntimeConfig`].
#[async_trait]
pub trait AsyncConfigStore: Send + Sync {
    /// Loads every configuration row visible to this process.
    async fn load_all(&self) -> Result<Vec<SystemConfigEntry>>;
}

/// Immutable generic snapshot used by synchronous runtime caches. Typed values are read with
/// [`ConfigKey::read`](crate::system::ConfigKey::read).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncConfigSnapshot<T = SystemConfigEntry> {
    values: HashMap<String, T>,
}

impl<T> Default for SyncConfigSnapshot<T> {
    fn default() -> Self {
        Self {
            values: HashMap::new(),
        }
    }
}

impl<T> SyncConfigSnapshot<T>
where
    T: RuntimeConfigRecord,
{
    /// Creates a snapshot from stored rows, keyed by config key.
    #[must_use]
    pub fn from_configs(configs: Vec<T>) -> Self {
        Self {
            values: configs
                .into_iter()
                .map(|config| (config.config_key().to_string(), config))
                .collect(),
        }
    }

    /// Returns the stored model for `key`.
    #[must_use]
    pub fn get_model(&self, key: &str) -> Option<&T> {
        self.values.get(key)
    }

    /// Returns the storage string for `key`.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.get_model(key).map(RuntimeConfigRecord::config_value)
    }

    /// Returns all values.
    #[must_use]
    pub fn values(&self) -> &HashMap<String, T> {
        &self.values
    }
}

impl<T> ConfigValueLookup for SyncConfigSnapshot<T>
where
    T: RuntimeConfigRecord,
{
    fn get_config_value(&self, key: &str) -> Option<String> {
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
/// use aster_forge_config::system::{ConfigKey, ConfigReadError, DerivedConfig, SyncRuntimeConfig};
/// use aster_forge_utils::setting::Switch;
///
/// const SIGNUP_OPEN: ConfigKey<Switch> = ConfigKey::new("signup_open", || Switch::from(false));
///
/// # fn rows() -> Vec<aster_forge_config::system::SystemConfigEntry> { Vec::new() }
/// let loaded = SyncRuntimeConfig::load_at_startup(rows());
/// let signup_open = DerivedConfig::new(&loaded, |values| {
///     Ok::<_, ConfigReadError>(SIGNUP_OPEN.read(values)?.get())
/// })?;
/// let values = loaded.into_config();
/// # assert!(!*signup_open.get());
/// # drop(values);
/// # Ok::<(), ConfigReadError>(())
/// ```
///
/// It is made only by [`SyncRuntimeConfig::load_at_startup`]:
///
/// ```compile_fail,E0451
/// let config = std::sync::Arc::new(aster_forge_config::system::SyncRuntimeConfig::new());
/// let loaded = aster_forge_config::system::Loaded::<aster_forge_config::system::SystemConfigEntry> { config };
/// ```
#[derive(Debug)]
pub struct Loaded<T = SystemConfigEntry> {
    config: std::sync::Arc<SyncRuntimeConfig<T>>,
}

impl<T> Loaded<T> {
    /// The cache, for [`DerivedConfig::new`].
    pub(crate) const fn config(&self) -> &std::sync::Arc<SyncRuntimeConfig<T>> {
        &self.config
    }

    /// The cache, to keep and to [`replace`](SyncRuntimeConfig::replace) on every later load,
    /// once the derived values are built.
    #[must_use]
    pub fn into_config(self) -> std::sync::Arc<SyncRuntimeConfig<T>> {
        self.config
    }
}

/// Immutable snapshot exposed by [`AsyncRuntimeConfig`]. Typed values are read with
/// [`ConfigKey::read`](crate::system::ConfigKey::read).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AsyncConfigSnapshot {
    values: HashMap<String, SystemConfigEntry>,
}

impl AsyncConfigSnapshot {
    /// Creates a snapshot from stored rows, keyed by config key.
    #[must_use]
    pub fn from_configs(configs: Vec<SystemConfigEntry>) -> Self {
        Self {
            values: configs
                .into_iter()
                .map(|config| (config.key.clone(), config))
                .collect(),
        }
    }

    /// Returns the stored model for `key`.
    #[must_use]
    pub fn get_model(&self, key: &str) -> Option<&SystemConfigEntry> {
        self.values.get(key)
    }

    /// Returns the storage string for `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.get_model(key).map(|config| config.value.as_str())
    }

    /// Returns all values.
    #[must_use]
    pub fn values(&self) -> &HashMap<String, SystemConfigEntry> {
        &self.values
    }
}

impl ConfigValueLookup for AsyncConfigSnapshot {
    fn get_config_value(&self, key: &str) -> Option<String> {
        self.get(key).map(ToOwned::to_owned)
    }
}

/// Description of one change applied to a runtime snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeConfigChange<T = SystemConfigEntry> {
    /// Key was inserted or changed. A row where only bookkeeping moved (`updated_at`,
    /// `updated_by`; see [`RuntimeConfigRecord::same_config_as`]) is stored without a change.
    Upserted(T),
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
#[derive(Debug, Default)]
pub struct SyncRuntimeConfig<T = SystemConfigEntry> {
    snapshot: StdRwLock<SyncConfigSnapshot<T>>,
    /// Counts the changes; moved only while `snapshot` is locked for writing.
    revision: AtomicU64,
}

impl<T> SyncRuntimeConfig<T>
where
    T: RuntimeConfigRecord,
{
    /// Creates an empty synchronous runtime cache.
    #[must_use]
    pub fn new() -> Self {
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
    pub fn load_at_startup(configs: Vec<T>) -> Loaded<T> {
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
    pub fn replace(&self, configs: Vec<T>) -> Vec<RuntimeConfigChange<T>> {
        let mut next = SyncConfigSnapshot::from_configs(configs);
        let mut guard = self.write_snapshot();
        let restart_required = preserve_restart_only_records(&guard.values, &mut next.values);
        let changes = diff_sync_snapshots(&guard, &next);
        *guard = next;
        if !changes.is_empty() {
            self.next_revision();
        }
        drop(guard);
        log_replaced(&changes, &restart_required);
        changes
    }

    /// Returns a cloned snapshot for lock-free derived-state processing.
    pub fn snapshot(&self) -> SyncConfigSnapshot<T> {
        self.read_snapshot().clone()
    }

    /// The keys [`Self::replace`] with `configs` would report, sorted. Changes nothing.
    pub(crate) fn changed_keys(&self, configs: Vec<T>) -> Vec<String> {
        let mut next = SyncConfigSnapshot::from_configs(configs);
        let guard = self.read_snapshot();
        preserve_restart_only_records(&guard.values, &mut next.values);
        diff_sync_snapshots(&guard, &next)
            .into_iter()
            .map(|change| match change {
                RuntimeConfigChange::Upserted(config) => config.config_key().to_string(),
                RuntimeConfigChange::Removed(key) => key,
            })
            .collect()
    }

    /// Returns the stored model for `key`.
    pub fn get_model(&self, key: &str) -> Option<T> {
        self.read_snapshot().get_model(key).cloned()
    }

    /// Returns the storage string for `key`.
    pub fn get(&self, key: &str) -> Option<String> {
        self.read_snapshot().get(key).map(ToOwned::to_owned)
    }

    /// Applies one row to the snapshot.
    ///
    /// If the incoming row requires restart and the key already exists, the
    /// update is ignored to preserve the in-process value until restart.
    pub fn apply(&self, config: T) -> Option<RuntimeConfigChange<T>> {
        let mut guard = self.write_snapshot();
        let key = config.config_key().to_string();
        if config.config_requires_restart() && guard.values.contains_key(&key) {
            let held = config_changed(guard.values.get(&key), &config);
            drop(guard);
            log_applied(&key, false, held);
            return None;
        }

        let changed = config_changed(guard.values.get(&key), &config);
        guard.values.insert(key.clone(), config.clone());
        if changed {
            self.next_revision();
        }
        drop(guard);
        log_applied(&key, changed, false);
        changed.then_some(RuntimeConfigChange::Upserted(config))
    }

    /// Removes one key from the snapshot.
    pub fn remove(&self, key: &str) -> Option<RuntimeConfigChange<T>> {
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
    fn versioned_snapshot(&self) -> (u64, SyncConfigSnapshot<T>) {
        let guard = self.read_snapshot();
        (self.revision(), guard.clone())
    }

    fn read_snapshot(&self) -> StdRwLockReadGuard<'_, SyncConfigSnapshot<T>> {
        match self.snapshot.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn write_snapshot(&self) -> StdRwLockWriteGuard<'_, SyncConfigSnapshot<T>> {
        match self.snapshot.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Async runtime configuration cache.
///
/// This type uses `tokio::sync::RwLock` and is intended for async-first
/// services that want to load and query runtime configuration through async
/// boundaries. Services with synchronous hot read paths should use
/// [`SyncRuntimeConfig`] instead.
#[derive(Debug, Default)]
pub struct AsyncRuntimeConfig {
    /// Serializes snapshot mutations, including the storage read performed by
    /// [`Self::reload`]. Snapshot readers use `snapshot` directly and never
    /// wait for this lock or for storage I/O.
    update_lock: Mutex<()>,
    snapshot: RwLock<AsyncConfigSnapshot>,
}

impl AsyncRuntimeConfig {
    /// Creates an empty async runtime cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            update_lock: Mutex::new(()),
            snapshot: RwLock::new(AsyncConfigSnapshot::default()),
        }
    }

    /// Reloads all values from `store` and returns the diff.
    ///
    /// Restart-only rows keep their in-process record when the key already
    /// exists (value and flags stay until restart), mirroring [`Self::apply`];
    /// the diff does not report those keys as changed. Removals are applied
    /// immediately, matching [`Self::remove`].
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`](crate::ConfigCoreError) when the backing store cannot load the latest runtime snapshot.
    pub async fn reload<S>(&self, store: &S) -> Result<Vec<RuntimeConfigChange>>
    where
        S: AsyncConfigStore + ?Sized,
    {
        // Keep the load and publication in one update sequence. Otherwise an
        // older, slower load can publish after a newer reload/apply/remove.
        let _update_guard = self.update_lock.lock().await;
        let mut next = AsyncConfigSnapshot::from_configs(store.load_all().await?);
        let mut guard = self.snapshot.write().await;
        let restart_required = preserve_restart_only_records(&guard.values, &mut next.values);
        let changes = diff_snapshots(&guard, &next);
        *guard = next;
        drop(guard);
        log_replaced(&changes, &restart_required);
        Ok(changes)
    }

    /// Returns a cloned snapshot for lock-free derived-state processing.
    pub async fn snapshot(&self) -> AsyncConfigSnapshot {
        self.snapshot.read().await.clone()
    }

    /// Returns the stored model for `key`.
    pub async fn get_model(&self, key: &str) -> Option<SystemConfigEntry> {
        self.snapshot.read().await.get_model(key).cloned()
    }

    /// Returns the storage string for `key`.
    pub async fn get(&self, key: &str) -> Option<String> {
        self.snapshot.read().await.get(key).map(ToOwned::to_owned)
    }

    /// Applies one row to the snapshot.
    ///
    /// If the incoming row requires restart and the key already exists, the
    /// update is ignored to preserve the in-process value until restart.
    pub async fn apply(&self, config: SystemConfigEntry) -> Option<RuntimeConfigChange> {
        let _update_guard = self.update_lock.lock().await;
        let mut guard = self.snapshot.write().await;
        if config.requires_restart && guard.values.contains_key(&config.key) {
            let held = config_changed(guard.values.get(&config.key), &config);
            drop(guard);
            log_applied(&config.key, false, held);
            return None;
        }

        let changed = config_changed(guard.values.get(&config.key), &config);
        guard.values.insert(config.key.clone(), config.clone());
        drop(guard);
        log_applied(&config.key, changed, false);
        changed.then_some(RuntimeConfigChange::Upserted(config))
    }

    /// Removes one key from the snapshot.
    pub async fn remove(&self, key: &str) -> Option<RuntimeConfigChange> {
        let _update_guard = self.update_lock.lock().await;
        let mut guard = self.snapshot.write().await;
        guard
            .values
            .remove(key)
            .map(|_| RuntimeConfigChange::Removed(key.to_string()))
    }
}

/// Keeps the in-process record for restart-only keys across a full snapshot
/// replacement, mirroring the single-row guard in `apply`: when the incoming
/// record is marked `requires_restart` and the key already exists, the stored
/// record (value and flags) is kept until the process restarts. Removals are
/// not guarded, matching `remove`. Returns the keys whose kept record differs
/// from the incoming one: the changes held until a restart.
fn preserve_restart_only_records<T>(
    previous: &HashMap<String, T>,
    next: &mut HashMap<String, T>,
) -> Vec<String>
where
    T: RuntimeConfigRecord,
{
    let mut held = Vec::new();
    for (key, incoming) in next.iter_mut() {
        if !incoming.config_requires_restart() {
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
/// at DEBUG, each changed key's name at TRACE. Never a value.
fn log_replaced<T: RuntimeConfigRecord>(
    changes: &[RuntimeConfigChange<T>],
    restart_required: &[String],
) {
    for key in restart_required {
        aster_forge_logging::trace!(key = %key, "runtime config change held until restart");
    }
    for change in changes {
        let key = match change {
            RuntimeConfigChange::Upserted(config) => config.config_key(),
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

/// A single-key `apply`'s decision: whether the key changed, or its change waits for a restart, at DEBUG,
/// and the key's name at TRACE. Never the value.
fn log_applied(key: &str, changed: bool, restart_required: bool) {
    aster_forge_logging::debug!(changed, restart_required, "runtime config entry applied");
    aster_forge_logging::trace!(key = %key, "runtime config entry applied to key");
}

/// Whether storing `next` changes what readers see: a new key, or a row that differs in more
/// than bookkeeping ([`RuntimeConfigRecord::same_config_as`]).
fn config_changed<T: RuntimeConfigRecord>(previous: Option<&T>, next: &T) -> bool {
    previous.is_none_or(|previous| !next.same_config_as(previous))
}

fn diff_snapshots(
    previous: &AsyncConfigSnapshot,
    next: &AsyncConfigSnapshot,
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

fn diff_sync_snapshots<T>(
    previous: &SyncConfigSnapshot<T>,
    next: &SyncConfigSnapshot<T>,
) -> Vec<RuntimeConfigChange<T>>
where
    T: RuntimeConfigRecord,
{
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

#[cfg(test)]
mod tests;
