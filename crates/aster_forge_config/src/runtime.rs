//! In-process runtime configuration snapshots.
//!
//! Runtime configuration is read often and updated rarely. This module keeps a
//! cloneable snapshot behind a lock, applies single-key changes, computes reload
//! diffs, and delegates persistence loading to a store trait implemented by
//! product crates.

use std::collections::{BTreeSet, HashMap};
use std::sync::{
    RwLock as StdRwLock, RwLockReadGuard as StdRwLockReadGuard,
    RwLockWriteGuard as StdRwLockWriteGuard,
};

use async_trait::async_trait;
use tokio::sync::{Mutex, RwLock};

use crate::{ConfigCoreError, ConfigValueLookup, Result, SystemConfigEntry};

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
}

/// Immutable snapshot exposed by [`AsyncRuntimeConfig`].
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
/// in-memory snapshot.
#[derive(Debug, Default)]
pub struct SyncRuntimeConfig<T = SystemConfigEntry> {
    snapshot: StdRwLock<SyncConfigSnapshot<T>>,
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
        preserve_restart_only_records(&guard.values, &mut next.values);
        let changes = diff_sync_snapshots(&guard, &next);
        *guard = next;
        changes
    }

    /// Returns a cloned snapshot for lock-free derived-state processing.
    pub fn snapshot(&self) -> SyncConfigSnapshot<T> {
        self.read_snapshot().clone()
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
            return None;
        }

        let changed = config_changed(guard.values.get(&key), &config);
        guard.values.insert(key, config.clone());
        changed.then_some(RuntimeConfigChange::Upserted(config))
    }

    /// Removes one key from the snapshot.
    pub fn remove(&self, key: &str) -> Option<RuntimeConfigChange<T>> {
        let mut guard = self.write_snapshot();
        guard
            .values
            .remove(key)
            .map(|_| RuntimeConfigChange::Removed(key.to_string()))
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
        preserve_restart_only_records(&guard.values, &mut next.values);
        let changes = diff_snapshots(&guard, &next);
        *guard = next;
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
            return None;
        }

        let changed = config_changed(guard.values.get(&config.key), &config);
        guard.values.insert(config.key.clone(), config.clone());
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
/// not guarded, matching `remove`.
fn preserve_restart_only_records<T>(previous: &HashMap<String, T>, next: &mut HashMap<String, T>)
where
    T: RuntimeConfigRecord,
{
    for (key, incoming) in next.iter_mut() {
        if !incoming.config_requires_restart() {
            continue;
        }
        if let Some(existing) = previous.get(key) {
            *incoming = existing.clone();
        }
    }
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
        ConfigCoreError::invalid_value(format!("{key} must be a positive integer"))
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
        ConfigCoreError::invalid_value(format!("{key} must be a non-negative integer"))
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
        ConfigCoreError::invalid_value(format!("{key} must be between {min} and {max}"))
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
    let parsed = parse_bool_like_value(value).ok_or_else(|| {
        ConfigCoreError::invalid_value(format!("{key} must be 'true' or 'false'"))
    })?;
    Ok(if parsed { "true" } else { "false" }.to_string())
}

/// Normalizes a strict `true`/`false` runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_strict_bool_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = parse_strict_bool_value(value).ok_or_else(|| {
        ConfigCoreError::invalid_value(format!("{key} must be 'true' or 'false'"))
    })?;
    Ok(if parsed { "true" } else { "false" }.to_string())
}

/// Normalizes a positive `u32` runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_positive_u32_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = parse_positive_u32(value).ok_or_else(|| {
        ConfigCoreError::invalid_value(format!("{key} must be a positive integer"))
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
        ConfigCoreError::invalid_value(format!("{key} must be between {min} and {max}"))
    })?;
    Ok(parsed.to_string())
}

/// Normalizes a finite `f32` runtime configuration value for storage.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the value is malformed, out of range, or not finite as required.
pub fn normalize_finite_f32_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = parse_finite_f32(value)
        .ok_or_else(|| ConfigCoreError::invalid_value(format!("{key} must be a finite number")))?;
    Ok(parsed.to_string())
}

/// Reads a positive `u64` from a runtime configuration lookup.
pub fn read_positive_u64<L>(lookup: &L, key: &str, default: u64) -> u64
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_positive_u64(&raw) {
                value
            } else {
                tracing::warn!(key, value = %raw, "invalid runtime config; using default");
                default
            }
        }
        None => default,
    }
}

/// Reads a positive `u32` from a runtime configuration lookup.
pub fn read_positive_u32<L>(lookup: &L, key: &str, default: u32) -> u32
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_positive_u32(&raw) {
                value
            } else {
                tracing::warn!(key, value = %raw, "invalid runtime config; using default");
                default
            }
        }
        None => default,
    }
}

/// Reads a non-negative `u64` from a runtime configuration lookup.
pub fn read_non_negative_u64<L>(lookup: &L, key: &str, default: u64) -> u64
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_non_negative_u64(&raw) {
                value
            } else {
                tracing::warn!(key, value = %raw, "invalid runtime config; using default");
                default
            }
        }
        None => default,
    }
}

/// Reads a `u64` within an inclusive range from a runtime configuration lookup.
pub fn read_bounded_u64<L>(lookup: &L, key: &str, default: u64, min: u64, max: u64) -> u64
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_bounded_u64(&raw, min, max) {
                value
            } else {
                tracing::warn!(
                    key,
                    value = %raw,
                    min,
                    max,
                    "invalid runtime config; using default"
                );
                default
            }
        }
        None => default,
    }
}

/// Reads a bounded `u8` from a runtime configuration lookup.
pub fn read_bounded_u8<L>(lookup: &L, key: &str, default: u8, min: u8, max: u8) -> u8
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_bounded_u8(&raw, min, max) {
                value
            } else {
                tracing::warn!(
                    key,
                    value = %raw,
                    min,
                    max,
                    "invalid runtime config; using default"
                );
                default
            }
        }
        None => default,
    }
}

/// Reads a positive `i32` from a runtime configuration lookup.
pub fn read_positive_i32<L>(lookup: &L, key: &str, default: i32) -> i32
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_positive_i32(&raw) {
                value
            } else {
                tracing::warn!(key, value = %raw, "invalid runtime config; using default");
                default
            }
        }
        None => default,
    }
}

/// Reads a finite `f32` from a runtime configuration lookup.
pub fn read_finite_f32<L>(lookup: &L, key: &str, default: f32) -> f32
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_finite_f32(&raw) {
                value
            } else {
                tracing::warn!(key, value = %raw, "invalid runtime config; using default");
                default
            }
        }
        None => default,
    }
}

/// Reads a bool-like value from a runtime configuration lookup.
pub fn read_bool<L>(lookup: &L, key: &str, default: bool) -> bool
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_bool_like_value(&raw) {
                value
            } else {
                tracing::warn!(key, value = %raw, "invalid runtime boolean config; using default");
                default
            }
        }
        None => default,
    }
}

/// Reads a positive `usize` from a runtime configuration lookup.
pub fn read_positive_usize<L>(lookup: &L, key: &str, default: usize) -> usize
where
    L: ConfigValueLookup + ?Sized,
{
    let default_u64 = u64::try_from(default).unwrap_or(u64::MAX);
    if let Ok(value) = usize::try_from(read_positive_u64(lookup, key, default_u64)) {
        value
    } else {
        tracing::warn!(key, "{key} exceeds usize; using default");
        default
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::{
        AsyncConfigStore, AsyncRuntimeConfig, RuntimeConfigChange, SyncRuntimeConfig,
        SystemConfigEntry, normalize_bool_config_value, normalize_bounded_u8_config_value,
        normalize_bounded_u64_config_value, normalize_finite_f32_config_value,
        normalize_non_negative_u64_config_value, normalize_positive_u32_config_value,
        normalize_positive_u64_config_value, normalize_strict_bool_config_value,
        parse_bool_like_value, parse_bounded_u8, parse_bounded_u64, parse_finite_f32,
        parse_non_negative_u64, parse_positive_i32, parse_positive_u32, parse_positive_u64,
        parse_strict_bool_value, read_bool, read_bounded_u8, read_bounded_u64, read_finite_f32,
        read_non_negative_u64, read_positive_i32, read_positive_u32, read_positive_u64,
        read_positive_usize,
    };
    use crate::{ConfigSource, ConfigValueType, ConfigVisibility, Result};

    fn config(key: &str, value: &str, requires_restart: bool) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::String,
            requires_restart,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            category: "general".to_string(),
            description: "test config".to_string(),
            namespace: String::new(),
            updated_at: chrono::DateTime::UNIX_EPOCH,
            updated_by: None,
        }
    }

    struct StaticStore(Vec<SystemConfigEntry>);

    #[async_trait]
    impl AsyncConfigStore for StaticStore {
        async fn load_all(&self) -> Result<Vec<SystemConfigEntry>> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn reload_replaces_snapshot_and_reports_changes() {
        let runtime_config = AsyncRuntimeConfig::new();

        let changes = runtime_config
            .reload(&StaticStore(vec![config("enabled", "yes", false)]))
            .await
            .unwrap();

        assert_eq!(changes.len(), 1);
        assert_eq!(
            runtime_config.snapshot().await.get_bool("enabled"),
            Some(true)
        );

        let changes = runtime_config
            .reload(&StaticStore(vec![config("limit", "10", false)]))
            .await
            .unwrap();

        assert_eq!(
            changes,
            vec![
                RuntimeConfigChange::Removed("enabled".to_string()),
                RuntimeConfigChange::Upserted(config("limit", "10", false)),
            ]
        );
        assert_eq!(runtime_config.snapshot().await.get_u64("limit"), Some(10));
    }

    #[tokio::test]
    async fn apply_ignores_hot_update_for_restart_required_existing_value() {
        let runtime_config = AsyncRuntimeConfig::new();
        runtime_config
            .apply(config("static_key", "old", false))
            .await;

        let change = runtime_config
            .apply(config("static_key", "new", true))
            .await;

        assert_eq!(change, None);
        assert_eq!(
            runtime_config.get("static_key").await.as_deref(),
            Some("old")
        );
    }

    #[tokio::test]
    async fn reload_preserves_restart_required_existing_values() {
        let runtime_config = AsyncRuntimeConfig::new();
        // First load inserts restart-only keys normally: nothing to preserve yet.
        runtime_config
            .reload(&StaticStore(vec![
                config("static_key", "old", true),
                config("hot_key", "v1", false),
            ]))
            .await
            .unwrap();

        let changes = runtime_config
            .reload(&StaticStore(vec![
                // Restart-only and already present: kept until restart.
                config("static_key", "new", true),
                // Hot key updates as usual.
                config("hot_key", "v2", false),
                // Restart-only but new: inserted on first sight.
                config("fresh_static", "fresh", true),
            ]))
            .await
            .unwrap();

        assert_eq!(
            changes,
            vec![
                RuntimeConfigChange::Upserted(config("fresh_static", "fresh", true)),
                RuntimeConfigChange::Upserted(config("hot_key", "v2", false)),
            ]
        );
        assert_eq!(
            runtime_config.get("static_key").await.as_deref(),
            Some("old")
        );
        assert_eq!(runtime_config.get("hot_key").await.as_deref(), Some("v2"));
        assert_eq!(
            runtime_config.get("fresh_static").await.as_deref(),
            Some("fresh")
        );
    }

    #[test]
    fn sync_runtime_config_supports_hot_reads_and_diffs() {
        let runtime_config = SyncRuntimeConfig::new();

        let changes = runtime_config.replace(vec![config("enabled", "yes", false)]);

        assert_eq!(changes.len(), 1);
        assert_eq!(runtime_config.get_bool("enabled"), Some(true));

        let changes = runtime_config.replace(vec![config("limit", "10", false)]);

        assert_eq!(
            changes,
            vec![
                RuntimeConfigChange::Removed("enabled".to_string()),
                RuntimeConfigChange::Upserted(config("limit", "10", false)),
            ]
        );
        assert_eq!(runtime_config.get_u64("limit"), Some(10));
        assert_eq!(runtime_config.snapshot().get("limit"), Some("10"));
    }

    #[test]
    fn sync_runtime_config_ignores_restart_required_hot_update() {
        let runtime_config = SyncRuntimeConfig::new();
        runtime_config.apply(config("static_key", "old", false));

        let change = runtime_config.apply(config("static_key", "new", true));

        assert_eq!(change, None);
        assert_eq!(runtime_config.get("static_key").as_deref(), Some("old"));
    }

    #[test]
    fn sync_replace_preserves_restart_required_existing_values() {
        let runtime_config = SyncRuntimeConfig::new();
        // First load inserts restart-only keys normally: nothing to preserve yet.
        runtime_config.replace(vec![
            config("static_key", "old", true),
            config("flagged_key", "old", false),
            config("hot_key", "v1", false),
        ]);

        let changes = runtime_config.replace(vec![
            // Restart-only and already present: kept until restart.
            config("static_key", "new", true),
            // The incoming row's flag decides, so this row is also kept;
            // the restart-required flag update itself is deferred.
            config("flagged_key", "new", true),
            // Hot key updates as usual.
            config("hot_key", "v2", false),
            // Restart-only but new: inserted on first sight.
            config("fresh_static", "fresh", true),
        ]);

        assert_eq!(
            changes,
            vec![
                RuntimeConfigChange::Upserted(config("fresh_static", "fresh", true)),
                RuntimeConfigChange::Upserted(config("hot_key", "v2", false)),
            ]
        );
        assert_eq!(runtime_config.get("static_key").as_deref(), Some("old"));
        assert_eq!(runtime_config.get("hot_key").as_deref(), Some("v2"));
        assert_eq!(runtime_config.get("fresh_static").as_deref(), Some("fresh"));
        // The whole record is preserved, including its flags.
        assert_eq!(
            runtime_config.get_model("flagged_key"),
            Some(config("flagged_key", "old", false))
        );
    }

    #[test]
    fn runtime_value_parsers_accept_expected_shapes() {
        assert_eq!(parse_bool_like_value(" yes "), Some(true));
        assert_eq!(parse_bool_like_value("off"), Some(false));
        assert_eq!(parse_bool_like_value("maybe"), None);
        assert_eq!(parse_strict_bool_value(" true "), Some(true));
        assert_eq!(parse_strict_bool_value("false"), Some(false));
        assert_eq!(parse_strict_bool_value("yes"), None);
        assert_eq!(parse_positive_u64("42"), Some(42));
        assert_eq!(parse_positive_u64("0"), None);
        assert_eq!(parse_positive_u32("42"), Some(42));
        assert_eq!(parse_positive_u32("4294967296"), None);
        assert_eq!(parse_non_negative_u64("0"), Some(0));
        assert_eq!(parse_non_negative_u64("-1"), None);
        assert_eq!(parse_bounded_u64("5", 4, 8), Some(5));
        assert_eq!(parse_bounded_u64("3", 4, 8), None);
        assert_eq!(parse_bounded_u64("9", 4, 8), None);
        assert_eq!(parse_bounded_u8("4", 1, 4), Some(4));
        assert_eq!(parse_bounded_u8("5", 1, 4), None);
        assert_eq!(parse_positive_i32("12"), Some(12));
        assert_eq!(parse_positive_i32("2147483648"), None);
        assert_eq!(parse_finite_f32("1.5"), Some(1.5));
        assert_eq!(parse_finite_f32("NaN"), None);
        assert_eq!(parse_finite_f32("inf"), None);
    }

    #[test]
    fn runtime_value_readers_use_defaults_for_invalid_values() {
        let lookup = std::collections::HashMap::from([
            ("positive".to_string(), "5".to_string()),
            ("zero".to_string(), "0".to_string()),
            ("bool".to_string(), "on".to_string()),
            ("bad".to_string(), "nope".to_string()),
            ("bounded".to_string(), "7".to_string()),
            ("bounded_u8".to_string(), "4".to_string()),
            ("out_of_range".to_string(), "12".to_string()),
            ("too_large_i32".to_string(), "2147483648".to_string()),
            ("finite".to_string(), "2.5".to_string()),
            ("nan".to_string(), "NaN".to_string()),
        ]);

        assert_eq!(read_positive_u64(&lookup, "positive", 1), 5);
        assert_eq!(read_positive_u32(&lookup, "positive", 1), 5);
        assert_eq!(read_positive_u64(&lookup, "zero", 1), 1);
        assert_eq!(read_non_negative_u64(&lookup, "zero", 9), 0);
        assert_eq!(read_bounded_u64(&lookup, "bounded", 1, 4, 8), 7);
        assert_eq!(read_bounded_u8(&lookup, "bounded_u8", 1, 1, 4), 4);
        assert_eq!(read_bounded_u64(&lookup, "out_of_range", 1, 4, 8), 1);
        assert_eq!(read_bounded_u8(&lookup, "out_of_range", 1, 1, 4), 1);
        assert!(read_bool(&lookup, "bool", false));
        assert!(read_bool(&lookup, "bad", true));
        assert_eq!(read_positive_i32(&lookup, "too_large_i32", 3), 3);
        assert_eq!(
            read_finite_f32(&lookup, "finite", 1.0).to_bits(),
            2.5_f32.to_bits()
        );
        assert_eq!(
            read_finite_f32(&lookup, "nan", 1.0).to_bits(),
            1.0_f32.to_bits()
        );
        assert_eq!(read_positive_usize(&lookup, "positive", 1), 5);
    }

    #[test]
    fn positive_u64_normalizer_trims_and_rejects_invalid_values() {
        assert_eq!(
            normalize_positive_u64_config_value("interval", " 60 ").unwrap(),
            "60"
        );
        assert!(normalize_positive_u64_config_value("interval", "0").is_err());
        assert!(normalize_positive_u64_config_value("interval", "abc").is_err());
    }

    #[test]
    fn numeric_normalizers_trim_and_reject_invalid_values() {
        assert_eq!(
            normalize_bool_config_value("enabled", " yes ").unwrap(),
            "true"
        );
        assert_eq!(
            normalize_bool_config_value("enabled", "OFF").unwrap(),
            "false"
        );
        assert!(normalize_bool_config_value("enabled", "sometimes").is_err());
        assert_eq!(
            normalize_strict_bool_config_value("strict_enabled", " true ").unwrap(),
            "true"
        );
        assert!(normalize_strict_bool_config_value("strict_enabled", "yes").is_err());
        assert_eq!(
            normalize_positive_u32_config_value("width", " 430 ").unwrap(),
            "430"
        );
        assert!(normalize_positive_u32_config_value("width", "0").is_err());
        assert_eq!(
            normalize_non_negative_u64_config_value("max_age", " 0 ").unwrap(),
            "0"
        );
        assert!(normalize_non_negative_u64_config_value("max_age", "-1").is_err());
        assert_eq!(
            normalize_bounded_u64_config_value("length", "5", 4, 8).unwrap(),
            "5"
        );
        assert!(normalize_bounded_u64_config_value("length", "9", 4, 8).is_err());
        assert_eq!(
            normalize_bounded_u8_config_value("supersampling", "4", 1, 4).unwrap(),
            "4"
        );
        assert!(normalize_bounded_u8_config_value("supersampling", "5", 1, 4).is_err());
        assert_eq!(
            normalize_finite_f32_config_value("scale", " 11.5 ").unwrap(),
            "11.5"
        );
        assert!(normalize_finite_f32_config_value("scale", "NaN").is_err());
    }
}
