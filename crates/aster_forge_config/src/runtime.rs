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

use crate::{ConfigCoreError, ConfigValueLookup, ConfigValueProblem, Result, SystemConfigEntry};

mod derived;
mod read;
mod refusals;

pub use derived::DerivedConfig;
pub use read::{
    read_bool, read_bounded_u8, read_bounded_u64, read_finite_f32, read_non_negative_u64,
    read_positive_i32, read_positive_u32, read_positive_u64, read_positive_usize,
};
use refusals::Refusals;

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

/// Immutable generic snapshot used by synchronous runtime caches.
///
/// Equality compares the values only: the record of refused reads
/// ([`ConfigValueLookup::first_refusal`]) is not configuration.
#[derive(Debug, Clone)]
pub struct SyncConfigSnapshot<T = SystemConfigEntry> {
    values: HashMap<String, T>,
    refusals: Refusals,
}

impl<T> Default for SyncConfigSnapshot<T> {
    fn default() -> Self {
        Self {
            values: HashMap::new(),
            refusals: Refusals::default(),
        }
    }
}

impl<T: PartialEq> PartialEq for SyncConfigSnapshot<T> {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}

impl<T: Eq> Eq for SyncConfigSnapshot<T> {}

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
            refusals: Refusals::default(),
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

    /// Parses a bool-like storage string for `key`.
    #[must_use]
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        let value = self.get(key)?;
        parse_bool_like_value(value)
    }

    /// Parses an i64 storage string for `key`.
    #[must_use]
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.get(key)?.trim().parse().ok()
    }

    /// Parses a u64 storage string for `key`.
    #[must_use]
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key)?.trim().parse().ok()
    }

    /// Returns a string value or `default`.
    pub fn get_string_or(&self, key: &str, default: &str) -> String {
        self.get(key)
            .map_or_else(|| default.to_string(), ToOwned::to_owned)
    }

    /// Returns a bool value or `default`.
    #[must_use]
    pub fn get_bool_or(&self, key: &str, default: bool) -> bool {
        self.get_bool(key).unwrap_or(default)
    }

    /// Returns an i64 value or `default`.
    #[must_use]
    pub fn get_i64_or(&self, key: &str, default: i64) -> i64 {
        self.get_i64(key).unwrap_or(default)
    }

    /// Returns a u64 value or `default`.
    #[must_use]
    pub fn get_u64_or(&self, key: &str, default: u64) -> u64 {
        self.get_u64(key).unwrap_or(default)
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

    fn first_refusal(&self, key: &str) -> bool {
        self.refusals.first(key)
    }
}

/// Immutable snapshot exposed by [`AsyncRuntimeConfig`].
///
/// Equality compares the values only, as for [`SyncConfigSnapshot`].
#[derive(Debug, Clone, Default)]
pub struct AsyncConfigSnapshot {
    values: HashMap<String, SystemConfigEntry>,
    refusals: Refusals,
}

impl PartialEq for AsyncConfigSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}

impl Eq for AsyncConfigSnapshot {}

impl AsyncConfigSnapshot {
    /// Creates a snapshot from stored rows, keyed by config key.
    #[must_use]
    pub fn from_configs(configs: Vec<SystemConfigEntry>) -> Self {
        Self {
            values: configs
                .into_iter()
                .map(|config| (config.key.clone(), config))
                .collect(),
            refusals: Refusals::default(),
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

    /// Parses a bool-like storage string for `key`.
    #[must_use]
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        let value = self.get(key)?;
        parse_bool_like_value(value)
    }

    /// Parses an i64 storage string for `key`.
    #[must_use]
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.get(key)?.trim().parse().ok()
    }

    /// Parses a u64 storage string for `key`.
    #[must_use]
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key)?.trim().parse().ok()
    }

    /// Returns a string value or `default`.
    pub fn get_string_or(&self, key: &str, default: &str) -> String {
        self.get(key)
            .map_or_else(|| default.to_string(), ToOwned::to_owned)
    }

    /// Returns a bool value or `default`.
    #[must_use]
    pub fn get_bool_or(&self, key: &str, default: bool) -> bool {
        self.get_bool(key).unwrap_or(default)
    }

    /// Returns an i64 value or `default`.
    #[must_use]
    pub fn get_i64_or(&self, key: &str, default: i64) -> i64 {
        self.get_i64(key).unwrap_or(default)
    }

    /// Returns a u64 value or `default`.
    #[must_use]
    pub fn get_u64_or(&self, key: &str, default: u64) -> u64 {
        self.get_u64(key).unwrap_or(default)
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

    fn first_refusal(&self, key: &str) -> bool {
        self.refusals.first(key)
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

    /// Parses a bool-like storage string for `key`.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.read_snapshot().get_bool(key)
    }

    /// Parses an i64 storage string for `key`.
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.read_snapshot().get_i64(key)
    }

    /// Parses a u64 storage string for `key`.
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.read_snapshot().get_u64(key)
    }

    /// Returns a string value or `default`.
    pub fn get_string_or(&self, key: &str, default: &str) -> String {
        self.read_snapshot().get_string_or(key, default)
    }

    /// Returns a bool value or `default`.
    pub fn get_bool_or(&self, key: &str, default: bool) -> bool {
        self.read_snapshot().get_bool_or(key, default)
    }

    /// Returns an i64 value or `default`.
    pub fn get_i64_or(&self, key: &str, default: i64) -> i64 {
        self.read_snapshot().get_i64_or(key, default)
    }

    /// Returns a u64 value or `default`.
    pub fn get_u64_or(&self, key: &str, default: u64) -> u64 {
        self.read_snapshot().get_u64_or(key, default)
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
        if changed {
            guard.refusals.forget(&key);
        }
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
        guard.refusals.forget(key);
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
    /// Returns [`ConfigCoreError`] when the backing store cannot load the latest runtime snapshot.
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
        if changed {
            guard.refusals.forget(&config.key);
        }
        guard.values.insert(config.key.clone(), config.clone());
        drop(guard);
        log_applied(&config.key, changed, false);
        changed.then_some(RuntimeConfigChange::Upserted(config))
    }

    /// Removes one key from the snapshot.
    pub async fn remove(&self, key: &str) -> Option<RuntimeConfigChange> {
        let _update_guard = self.update_lock.lock().await;
        let mut guard = self.snapshot.write().await;
        guard.refusals.forget(key);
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

/// Parses a bool-like runtime configuration value.
#[must_use]
pub fn parse_bool_like_value(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Parses a strict `true`/`false` runtime configuration value.
#[must_use]
pub fn parse_strict_bool_value(value: &str) -> Option<bool> {
    match value.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Parses a positive `u64` runtime configuration value.
#[must_use]
pub fn parse_positive_u64(value: &str) -> Option<u64> {
    let parsed = value.trim().parse::<u64>().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Parses a positive `u32` runtime configuration value.
#[must_use]
pub fn parse_positive_u32(value: &str) -> Option<u32> {
    let parsed = value.trim().parse::<u32>().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Parses a non-negative `u64` runtime configuration value.
#[must_use]
pub fn parse_non_negative_u64(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

/// Parses a `u64` runtime configuration value within an inclusive range.
#[must_use]
pub fn parse_bounded_u64(value: &str, min: u64, max: u64) -> Option<u64> {
    let parsed = value.trim().parse::<u64>().ok()?;
    (min..=max).contains(&parsed).then_some(parsed)
}

/// Parses a `u8` runtime configuration value within an inclusive range.
#[must_use]
pub fn parse_bounded_u8(value: &str, min: u8, max: u8) -> Option<u8> {
    let parsed = value.trim().parse::<u8>().ok()?;
    (min..=max).contains(&parsed).then_some(parsed)
}

/// Parses a positive `i32` runtime configuration value.
#[must_use]
pub fn parse_positive_i32(value: &str) -> Option<i32> {
    let parsed = value.trim().parse::<i32>().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Parses a finite `f32` runtime configuration value.
#[must_use]
pub fn parse_finite_f32(value: &str) -> Option<f32> {
    let parsed = value.trim().parse::<f32>().ok()?;
    parsed.is_finite().then_some(parsed)
}

/// Normalizes a positive integer runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_positive_u64_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = parse_positive_u64(value).ok_or_else(|| {
        ConfigCoreError::invalid_value_of(key, ConfigValueProblem::NotPositiveInteger)
    })?;
    Ok(parsed.to_string())
}

/// Normalizes a non-negative integer runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_non_negative_u64_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = parse_non_negative_u64(value).ok_or_else(|| {
        ConfigCoreError::invalid_value_of(key, ConfigValueProblem::NotNonNegativeInteger)
    })?;
    Ok(parsed.to_string())
}

/// Normalizes a bounded `u64` runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_bounded_u64_config_value(
    key: &str,
    value: &str,
    min: u64,
    max: u64,
) -> Result<String> {
    let parsed = parse_bounded_u64(value, min, max).ok_or_else(|| {
        ConfigCoreError::invalid_value_of(key, ConfigValueProblem::OutOfRange { min, max })
    })?;
    Ok(parsed.to_string())
}

/// Normalizes a bool-like runtime configuration value for storage.
///
/// Accepted input forms match [`parse_bool_like_value`]. The stored value is
/// always the canonical string `true` or `false`.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_bool_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = parse_bool_like_value(value)
        .ok_or_else(|| ConfigCoreError::invalid_value_of(key, ConfigValueProblem::NotBoolean))?;
    Ok(if parsed { "true" } else { "false" }.to_string())
}

/// Normalizes a strict `true`/`false` runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_strict_bool_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = parse_strict_bool_value(value)
        .ok_or_else(|| ConfigCoreError::invalid_value_of(key, ConfigValueProblem::NotBoolean))?;
    Ok(if parsed { "true" } else { "false" }.to_string())
}

/// Normalizes a positive `u32` runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_positive_u32_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = parse_positive_u32(value).ok_or_else(|| {
        ConfigCoreError::invalid_value_of(key, ConfigValueProblem::NotPositiveInteger)
    })?;
    Ok(parsed.to_string())
}

/// Normalizes a bounded `u8` runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_bounded_u8_config_value(
    key: &str,
    value: &str,
    min: u8,
    max: u8,
) -> Result<String> {
    let parsed = parse_bounded_u8(value, min, max).ok_or_else(|| {
        let (min, max) = (u64::from(min), u64::from(max));
        ConfigCoreError::invalid_value_of(key, ConfigValueProblem::OutOfRange { min, max })
    })?;
    Ok(parsed.to_string())
}

/// Normalizes a finite `f32` runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_finite_f32_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = parse_finite_f32(value).ok_or_else(|| {
        ConfigCoreError::invalid_value_of(key, ConfigValueProblem::NotFiniteNumber)
    })?;
    Ok(parsed.to_string())
}

#[cfg(test)]
mod tests;
