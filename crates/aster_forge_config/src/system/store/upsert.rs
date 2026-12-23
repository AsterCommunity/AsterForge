//! Writing one value under its row lock: the upsert, the shared insert-or-lock helpers and the
//! in-transaction value checks that seeding, repair and upsert use.

use std::collections::HashMap;

use chrono::{DateTime, TimeDelta};
use sea_orm::{ActiveModelTrait, ColumnTrait as _, Condition, Set};

use aster_forge_db::clock::TxnClock;
use aster_forge_db::lock::{self, Inserted, Locked, LockedOne};
use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};

use super::entity::{ActiveModel, Column, Entity, Model};
use super::rows::{custom_row, system_row};
use super::{
    Result, SYSTEM_CONFIG_VALUE_MAX_BYTES, SystemConfigStoreError, SystemConfigUpsert, database,
    find_entry, key_not_found, lock_row,
};
use crate::system::registry::StoreRegistry;
use crate::system::{
    CheckedValue, ConfigDefinition, ConfigSensitivity, ConfigSource, StorageValue,
    SystemConfigEntry,
};

/// Refuses a value longer than a config row stores ([`SYSTEM_CONFIG_VALUE_MAX_BYTES`]).
pub(super) fn check_value_size(key: &str, value: &str) -> Result<()> {
    if value.len() > SYSTEM_CONFIG_VALUE_MAX_BYTES {
        return Err(SystemConfigStoreError::ValueTooLarge {
            key: key.to_owned(),
            max_bytes: SYSTEM_CONFIG_VALUE_MAX_BYTES,
        });
    }
    Ok(())
}

/// The stable name of the singleton row whose lock serializes dependency-validated writes.
const DEPENDENCY_LOCK_NAME: &str = "dependency_validator";

/// Locks the singleton dependency-validator row in `txn`, serializing every write that runs a
/// dependency validator (and every startup seed carrying one) across transactions and processes
/// until the transaction ends. Call it before locking or inserting any configuration row.
///
/// The row is created on first use. `touch_one_for_update` locks an existing row
/// (`SELECT ... FOR UPDATE` on `PostgreSQL` and `MySQL`; a no-op `UPDATE` plus read on `SQLite`).
/// When absent, `insert_locked` creates it and holds its lock until the transaction ends; a
/// concurrent creator's insert waits on the same unique key and the loop then locks the committed
/// row. On `MySQL`'s generated-key insert form a taken key locks the existing row exclusively.
pub(super) async fn lock_dependency_validators(txn: &impl InTransaction) -> Result<()> {
    for _ in 0..2 {
        let filter =
            Condition::all().add(super::dependency_lock::Column::Name.eq(DEPENDENCY_LOCK_NAME));
        let locked = lock::touch_one_for_update::<super::dependency_lock::Entity>(
            txn,
            filter,
            super::dependency_lock::Column::Name,
        )
        .await
        .map_err(database)?;
        if matches!(locked, LockedOne::Found(_)) {
            return Ok(());
        }
        let row = super::dependency_lock::ActiveModel {
            name: Set(DEPENDENCY_LOCK_NAME.to_owned()),
            ..Default::default()
        };
        if lock::insert_locked(txn, row)
            .await
            .map_err(database)?
            .is_some()
        {
            return Ok(());
        }
    }
    // A taken name normally becomes visible on the second read. But `insert_locked` skips
    // *any* unique conflict: a lagging generated id can collide twice, advancing on each try.
    // Retry the whole transaction; no configuration key was missing.
    Err(SystemConfigStoreError::Database(DbError::Inferred {
        kind: DatabaseErrorKind::SerializationFailure,
        what: "the system config dependency lock could not be acquired after conflicting inserts",
    }))
}

/// `value` of the registered `key`, checked by `registry` in `txn`: against the rows of `txn` when
/// the setting has a dependency validator, which reads them, and against no rows otherwise. This
/// is the store's authoritative check: startup seeding and repair use it, and `upsert` re-runs it
/// under the shared dependency lock (acquired before the row lock) for a dependency-validated
/// key, so it sees the rows committed before it runs, including concurrent writes to different
/// dependency keys. The caller-side check in
/// [`ConfigRegistry::normalize_value`](crate::system::ConfigRegistry::normalize_value) is an early
/// check against the caller's lookup, not a substitute for this one.
pub(super) async fn check_in(
    txn: &impl InTransaction,
    registry: &dyn StoreRegistry,
    key: &str,
    value: &str,
) -> Result<CheckedValue> {
    let values = if registry.has_dependency_validator(key) {
        super::list_entries(txn)
            .await?
            .into_iter()
            .map(|row| (row.key, row.value))
            .collect()
    } else {
        HashMap::new()
    };
    registry
        .check(&values, key, value)
        .map_err(SystemConfigStoreError::RefusedValue)
}

/// What [`insert_or_lock`] found: either way the row is locked until the transaction ends.
pub(super) enum InsertOrLock<'t> {
    /// The row was inserted, with the epoch as its `updated_at` until it is stamped.
    Inserted(Inserted<'t, Entity>),
    /// A row with the key existed.
    Locked(Locked<'t, Model>),
}

/// Inserts `row` unless its key exists, in which case it locks the existing row. A row deleted
/// between the insert attempt and the lock (a concurrent delete that held it) gets one more
/// insert attempt. `row` carries the epoch as `updated_at`: the clock is read only once this
/// returns, after the insert or the lock (D1).
pub(super) async fn insert_or_lock<'t>(
    txn: &'t impl InTransaction,
    row: impl Fn() -> ActiveModel,
    key: &str,
) -> Result<InsertOrLock<'t>> {
    for _ in 0..2 {
        if let Some(inserted) = lock::insert_locked(txn, row()).await.map_err(database)? {
            return Ok(InsertOrLock::Inserted(inserted));
        }
        if let LockedOne::Found(existing) = lock_row(txn, key).await? {
            return Ok(InsertOrLock::Locked(existing));
        }
    }
    Err(key_not_found(key))
}

/// Sets the `updated_at` of a row [`insert_or_lock`] inserted from a reading taken now, after
/// the insert.
pub(super) async fn stamp(clock: &TxnClock, inserted: Inserted<'_, Entity>) -> Result<()> {
    inserted
        .stamp(clock, [(Column::UpdatedAt, TimeDelta::zero())])
        .await
        .map_err(SystemConfigStoreError::AfterInsert)?;
    Ok(())
}

/// The store's definition of a checked value's key, when the store's registry checked it (the
/// same [`RegistryId`](crate::system::RegistryId)); [`SystemConfigStoreError::ForeignCheckedValue`]
/// when another registry did, whatever the key.
fn own_definition(
    registry: &'static dyn StoreRegistry,
    value: &CheckedValue,
) -> Result<&'static ConfigDefinition> {
    // Same registry id, so the same definitions: the index finds the definition the value was
    // checked against.
    (value.registry() == registry.id())
        .then(|| registry.definition_at(value.index()))
        .flatten()
        .filter(|definition| definition.key() == value.key())
        .ok_or_else(|| SystemConfigStoreError::ForeignCheckedValue {
            key: value.key().to_owned(),
        })
}

pub(super) async fn upsert_row(
    txn: &impl InTransaction,
    clock: &TxnClock,
    registry: &'static dyn StoreRegistry,
    request: SystemConfigUpsert,
) -> Result<SystemConfigEntry> {
    // A placeholder: an inserted row gets its time from `stamp`, after the insert.
    let now = DateTime::UNIX_EPOCH;
    let (key, value) = (request.value.key(), request.value.as_str());
    check_value_size(key, value)?;
    let definition = registry.get(key);
    // The value comes from the registry that made it; the row's metadata from this store's.
    match (&request.value, definition) {
        (StorageValue::Registered(value), _) => {
            own_definition(registry, value)?;
        }
        (StorageValue::Custom(_), Some(_)) => {
            return Err(SystemConfigStoreError::RegisteredKeyAsCustom {
                key: key.to_owned(),
            });
        }
        (StorageValue::Custom(_), None) => {}
    }
    if definition.is_some() && request.sensitivity.is_some() {
        return Err(SystemConfigStoreError::SensitivityOnSystemKey {
            key: key.to_owned(),
        });
    }
    let new_row = || {
        definition.map_or_else(
            || {
                custom_row(
                    key,
                    value.to_owned(),
                    request.visibility.unwrap_or_default(),
                    request
                        .sensitivity
                        .unwrap_or(ConfigSensitivity::NotSensitive),
                    now,
                    request.updated_by,
                )
            },
            |definition| system_row(definition, value.to_owned(), now, request.updated_by),
        )
    };
    // A dependency-validated write locks the shared dependency row before it touches its own
    // row: concurrent writes to two different dependency keys serialize there, so each sees the
    // rows committed before its check. The caller-side check in `normalize_value` ran against the
    // caller's lookup (usually the runtime snapshot) and is only an early refusal.
    let dependency_validated = registry.has_dependency_validator(key);
    if dependency_validated {
        lock_dependency_validators(txn).await?;
        aster_forge_db::pause_point!("system_config_upsert.after_dependency_lock");
    }
    let existing = insert_or_lock(txn, new_row, key).await?;
    if dependency_validated {
        check_in(txn, registry, key, value).await?;
    }
    let existing = match existing {
        InsertOrLock::Inserted(inserted) => {
            stamp(clock, inserted).await?;
            return find_entry(txn, key)
                .await?
                .ok_or_else(|| key_not_found(key));
        }
        InsertOrLock::Locked(existing) => existing,
    };
    aster_forge_db::pause_point!("system_config_upsert.after_lock");
    // Read under the lock: a writer that waited never stamps a time before the one it follows.
    let now = clock
        .now(&existing)
        .map_err(SystemConfigStoreError::Clock)?;
    let existing = existing.into_row();
    let custom = definition.is_none() && existing.source == ConfigSource::Custom;
    if !custom && request.sensitivity.is_some() {
        return Err(SystemConfigStoreError::SensitivityOnSystemKey {
            key: key.to_owned(),
        });
    }
    if existing.is_sensitive && request.sensitivity == Some(ConfigSensitivity::NotSensitive) {
        return Err(SystemConfigStoreError::SensitivityRemoval {
            key: key.to_owned(),
        });
    }
    let mut active: ActiveModel = existing.into();
    active.value = Set(value.to_owned());
    if custom {
        if let Some(visibility) = request.visibility {
            active.visibility = Set(visibility);
        }
        if request.sensitivity == Some(ConfigSensitivity::Sensitive) {
            active.is_sensitive = Set(true);
        }
    }
    active.updated_at = Set(now);
    active.updated_by = Set(request.updated_by);
    Ok(active.update(txn).await.map_err(database)?.into_entry())
}
