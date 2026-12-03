//! Database-backed system configuration store (feature `store`).
//!
//! The table `aster_forge_system_config` belongs to this crate's domain ([`DOMAIN`]): system
//! definitions are seeded from a product [`ConfigRegistry`], custom values are scalar strings,
//! public or authenticated custom values can be exposed to clients, and startup repairs system
//! metadata without overwriting stored values. Its entity is crate-private, its migration entries
//! are `crate::migrations()` (feature `migrations`), and products reach it only through
//! [`SystemConfigStore`], whose records are [`SystemConfigEntry`]. Product crates still own their
//! definitions, validation callbacks, audit records and API presentation.
//!
//! Write boundary: [`SystemConfigStore::upsert_in`] and
//! [`SystemConfigStore::ensure_system_value_if_missing`] persist the supplied storage string
//! verbatim. The registry supplies metadata, not write validation: callers validate the logical
//! value first, then perform any product-owned secret encoding. Write and audit in one
//! transaction; update snapshots and publish reload hints only after it commits.
//!
//! Concurrency: keys compare byte for byte on every backend (`utf8mb4_0900_bin` on `MySQL`), and
//! every write that depends on the stored row (an upsert of an existing key, a delete, a rewrite)
//! locks that row first, as [`SystemConfigStore::lock_key_in`] does, and decides on the locked
//! row. A concurrent writer waits for the transaction instead of being overwritten by a decision
//! made on an older read.

use aster_forge_db::lock::LockingSelect;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_db::{DbError, transaction};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    DatabaseTransaction, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    TryInsertResult,
};

use crate::registry::ConfigSeedRecord;
use crate::{
    ConfigCoreError, ConfigDefinition, ConfigRegistry, ConfigSource, ConfigValueType,
    ConfigVisibility, SystemConfigEntry,
};

pub(crate) mod entity;

use entity::{ActiveModel, Column, Entity, Model};

/// The config domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.config/<entry>`) and [`SystemConfigStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.config");

/// The most rows one [`SystemConfigStore::list_page`] returns.
pub const SYSTEM_CONFIG_PAGE_MAX_LIMIT: u64 = 100;

/// Errors returned by [`SystemConfigStore`]. Match on the variant; the display text is for logs.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SystemConfigStoreError {
    /// No row has the key.
    #[error("config key '{key}' not found")]
    KeyNotFound {
        /// The requested key.
        key: String,
    },
    /// The row is system-sourced and cannot be deleted.
    #[error("cannot delete system config '{key}'")]
    SystemKeyDeletionForbidden {
        /// The system key.
        key: String,
    },
    /// The registry does not declare the system key.
    #[error("system config key '{key}' is not registered")]
    UnregisteredSystemKey {
        /// The unregistered key.
        key: String,
    },
    /// The upsert set a sensitivity on a system key; the registry decides those.
    #[error("the sensitivity of system config '{key}' comes from the registry")]
    SensitivityOnSystemKey {
        /// The system key.
        key: String,
    },
    /// The upsert would clear the sensitivity of a sensitive custom row; sensitivity can only be
    /// added.
    #[error("config '{key}' is sensitive and stays sensitive")]
    SensitivityRemoval {
        /// The sensitive key.
        key: String,
    },
    /// The registry's defaults are invalid (a normalizer or dependency validator rejected one).
    #[error("the config registry's defaults are invalid")]
    InvalidRegistry(#[source] ConfigCoreError),
    /// A database operation failed. The driver's text stays in the source, with Forge's
    /// classification ([`DbError::is_retryable`], [`DbError::database_error_kind`]).
    #[error("the system config database operation failed")]
    Database(#[from] DbError),
}

type Result<T> = std::result::Result<T, SystemConfigStoreError>;

fn database(error: sea_orm::DbErr) -> SystemConfigStoreError {
    SystemConfigStoreError::Database(DbError::from(error))
}

/// Which custom rows a client may see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigAudience {
    /// Anonymous clients: `public` rows only.
    Public,
    /// Signed-in clients: `public` and `authenticated` rows.
    Authenticated,
}

/// The sensitivity an upsert asks for on a custom key (system keys take the registry's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigSensitivity {
    /// Redacted in APIs and audit logs.
    Sensitive,
    /// Not redacted. Refused for a row that is already sensitive.
    NotSensitive,
}

/// A write of one storage value.
#[derive(Clone, Copy, Debug)]
pub struct SystemConfigUpsert<'a> {
    /// Stable configuration key.
    pub key: &'a str,
    /// Storage string, already validated and encoded by the caller; written verbatim.
    pub value: &'a str,
    /// Visibility for a custom key (system keys take the registry's); `None` keeps the stored
    /// one, or `private` for a new row.
    pub visibility: Option<ConfigVisibility>,
    /// Sensitivity for a custom key (system keys take the registry's; setting one is refused);
    /// `None` keeps the stored one, or not sensitive for a new row. It can only be added.
    pub sensitivity: Option<ConfigSensitivity>,
    /// The actor recorded as the last updater.
    pub updated_by: Option<i64>,
}

/// One page request of [`SystemConfigStore::list_page`], by ascending id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemConfigPageRequest {
    /// Rows per page, clamped to `1..=`[`SYSTEM_CONFIG_PAGE_MAX_LIMIT`].
    pub limit: u64,
    /// The last id of the previous page; `None` for the first page.
    pub after_id: Option<i64>,
}

/// One page of [`SystemConfigStore::list_page`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemConfigPage {
    /// The rows, by ascending id.
    pub items: Vec<SystemConfigEntry>,
    /// Rows in the table.
    pub total: u64,
    /// Whether more rows follow the last one.
    pub has_more: bool,
}

/// What [`SystemConfigStore::ensure_defaults`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeedReport {
    /// Default rows inserted.
    pub inserted: usize,
    /// Deprecated rows deleted.
    pub deprecated_deleted: u64,
}

/// What [`SystemConfigStore::ensure_system_value_if_missing`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seeded {
    /// The row was inserted with the given value.
    Inserted,
    /// A row already existed; nothing changed.
    AlreadyPresent,
}

/// The product inputs of [`SystemConfigStore`]: its registry and the system keys it no longer
/// declares.
#[derive(Clone, Copy, Debug)]
pub struct SystemConfigStoreConfig {
    registry: &'static ConfigRegistry,
    deprecated_keys: &'static [&'static str],
}

impl SystemConfigStoreConfig {
    /// The product's registry and the deprecated system keys [`SystemConfigStore::ensure_defaults`]
    /// deletes.
    #[must_use]
    pub const fn new(
        registry: &'static ConfigRegistry,
        deprecated_keys: &'static [&'static str],
    ) -> Self {
        Self {
            registry,
            deprecated_keys,
        }
    }
}

/// The system configuration store over `aster_forge_system_config`.
///
/// Built once at startup with `ForgeStore::connect_with(&ready, SystemConfigStoreConfig::new(..))`
/// from the `ForgeReady` that `aster_forge_db_migration::run_product_migrations` (with
/// `aster_forge_config::migrations()` extended) or a `SchemaPreflight` requiring this store
/// returns, then cloned where it is needed (clones share the pool). Reads and the non-transactional
/// writes use that connection; a store connected from a reader's `ForgeReady` reads through the
/// reader. Writes that must commit with product data take the product's transaction (`_in`).
///
/// There is no other constructor, and the entity is not public:
///
/// ```compile_fail,E0599
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_config::SystemConfigStore {
///     aster_forge_config::SystemConfigStore::new(db)
/// }
/// ```
///
/// ```compile_fail,E0603
/// let _ = aster_forge_config::store::entity::Entity;
/// ```
///
/// ```compile_fail,E0425
/// let _ = aster_forge_config::Entity;
/// ```
#[derive(Clone, Debug)]
pub struct SystemConfigStore {
    db: DatabaseConnection,
    config: SystemConfigStoreConfig,
}

impl ForgeStore for SystemConfigStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = SystemConfigStoreConfig;

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<Entity>()]
    }

    fn assemble(proof: Verified<Self>, config: SystemConfigStoreConfig) -> Self {
        Self {
            db: proof.into_connection(),
            config,
        }
    }
}

impl SystemConfigStore {
    /// Every row, by ascending id.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when the query fails.
    pub async fn list_all(&self) -> Result<Vec<SystemConfigEntry>> {
        Ok(Entity::find()
            .order_by_asc(Column::Id)
            .all(&self.db)
            .await
            .map_err(database)?
            .into_iter()
            .map(Model::into_entry)
            .collect())
    }

    /// One page by ascending id, after `request.after_id`.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when a query fails.
    pub async fn list_page(&self, request: SystemConfigPageRequest) -> Result<SystemConfigPage> {
        let limit = request.limit.clamp(1, SYSTEM_CONFIG_PAGE_MAX_LIMIT);
        let total = Entity::find().count(&self.db).await.map_err(database)?;
        let mut query = Entity::find();
        if let Some(after_id) = request.after_id {
            query = query.filter(Column::Id.gt(after_id));
        }
        let mut items: Vec<SystemConfigEntry> = query
            .order_by_asc(Column::Id)
            .limit(limit + 1)
            .all(&self.db)
            .await
            .map_err(database)?
            .into_iter()
            .map(Model::into_entry)
            .collect();
        // At most 101 rows: the conversion cannot fail.
        let has_more = items.len() > usize::try_from(limit).unwrap_or(usize::MAX);
        items.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok(SystemConfigPage {
            items,
            total,
            has_more,
        })
    }

    /// The row with `key`.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when the query fails.
    pub async fn find(&self, key: &str) -> Result<Option<SystemConfigEntry>> {
        Ok(find_model(&self.db, key).await?.map(Model::into_entry))
    }

    /// The custom rows `audience` may see, by key.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when the query fails.
    pub async fn list_visible_custom(
        &self,
        audience: ConfigAudience,
    ) -> Result<Vec<SystemConfigEntry>> {
        let mut visible = Condition::any().add(Column::Visibility.eq(ConfigVisibility::Public));
        if audience == ConfigAudience::Authenticated {
            visible = visible.add(Column::Visibility.eq(ConfigVisibility::Authenticated));
        }
        Ok(Entity::find()
            .filter(Column::Source.eq(ConfigSource::Custom))
            .filter(visible)
            .order_by_asc(Column::Key)
            .all(&self.db)
            .await
            .map_err(database)?
            .into_iter()
            .map(Model::into_entry)
            .collect())
    }

    /// Locks the row with `key` until `txn` ends, on every backend, and returns it as read under
    /// the lock.
    ///
    /// Config rows are the lock carrier for decisions that depend on their value (registration,
    /// a signature key, a concurrency limit): the returned row is the value to decide on, current
    /// as of the lock (a waiter sees what the previous holder committed). `PostgreSQL` and
    /// `MySQL` take `SELECT … FOR UPDATE`. `SQLite` has no row locks: the lock is a no-op
    /// `UPDATE` of the row, which takes the database write lock, so a second process on the same
    /// file waits on `busy_timeout`.
    ///
    /// On `SQLite`, call it before the transaction reads anything: a transaction that already
    /// read holds a read snapshot, and if another connection committed since, the write lock
    /// fails at once with `SQLITE_BUSY` instead of waiting. Restart the whole transaction then;
    /// retrying the statement alone cannot succeed.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::KeyNotFound`] when no row has the key, and
    /// [`SystemConfigStoreError::Database`] when the lock fails (a lock wait timeout included).
    pub async fn lock_key_in(
        &self,
        txn: &DatabaseTransaction,
        key: &str,
    ) -> Result<SystemConfigEntry> {
        lock_row(txn, key)
            .await?
            .map(Model::into_entry)
            .ok_or_else(|| key_not_found(key))
    }

    /// Writes one storage value in the product's transaction and returns the row.
    ///
    /// A registered key gets the registry's metadata on insert; any other key is a custom
    /// `string` row. `request.value` is written verbatim (see the module docs for the write
    /// boundary). Neither commits nor updates snapshots: do that after the commit.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::SensitivityOnSystemKey`] and
    /// [`SystemConfigStoreError::SensitivityRemoval`] for a refused sensitivity;
    /// [`SystemConfigStoreError::KeyNotFound`] when the row vanished twice between the insert
    /// attempt and the lock; [`SystemConfigStoreError::Database`] when a statement fails.
    pub async fn upsert_in(
        &self,
        txn: &DatabaseTransaction,
        request: SystemConfigUpsert<'_>,
    ) -> Result<SystemConfigEntry> {
        upsert_row(txn, self.config.registry, request).await
    }

    /// [`Self::upsert_in`] in a transaction of its own on the store's connection.
    ///
    /// # Errors
    ///
    /// As [`Self::upsert_in`].
    pub async fn upsert(&self, request: SystemConfigUpsert<'_>) -> Result<SystemConfigEntry> {
        let registry = self.config.registry;
        transaction::with_transaction(&self.db, async |txn| {
            upsert_row(txn, registry, request).await
        })
        .await
    }

    /// Deletes a custom row in the product's transaction, deciding on the locked row.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::KeyNotFound`] when no row has the key,
    /// [`SystemConfigStoreError::SystemKeyDeletionForbidden`] for a system row, and
    /// [`SystemConfigStoreError::Database`] when a statement fails.
    pub async fn delete_custom_in(&self, txn: &DatabaseTransaction, key: &str) -> Result<()> {
        let existing = lock_row(txn, key)
            .await?
            .ok_or_else(|| key_not_found(key))?;
        aster_forge_db::pause_point!("system_config_delete.after_lock");
        if existing.source == ConfigSource::System {
            return Err(SystemConfigStoreError::SystemKeyDeletionForbidden {
                key: key.to_owned(),
            });
        }
        Entity::delete_by_id(existing.id)
            .exec(txn)
            .await
            .map_err(database)?;
        Ok(())
    }

    /// Rewrites the stored value of `key` in the product's transaction when `rewrite` returns a
    /// new one, for startup normalization of a stored format. Returns whether it wrote. `rewrite`
    /// sees the locked row's value, so a value committed concurrently is never overwritten with
    /// the rewrite of an older one.
    ///
    /// `updated_at` and `updated_by` stay unchanged: a format rewrite does not change the value's
    /// meaning, so the admin UI and audit keep showing the last real editor.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when a statement fails. A missing row is not an
    /// error: nothing is rewritten.
    pub async fn rewrite_value_in(
        &self,
        txn: &DatabaseTransaction,
        key: &str,
        rewrite: impl FnOnce(&str) -> Option<String>,
    ) -> Result<bool> {
        let Some(existing) = lock_row(txn, key).await? else {
            return Ok(false);
        };
        aster_forge_db::pause_point!("system_config_rewrite.after_lock");
        let Some(value) = rewrite(&existing.value) else {
            return Ok(false);
        };
        if value == existing.value {
            return Ok(false);
        }
        Entity::update_many()
            .col_expr(Column::Value, Expr::value(value))
            .filter(Column::Id.eq(existing.id))
            .exec(txn)
            .await
            .map_err(database)?;
        Ok(true)
    }

    /// Startup seeding: deletes the deprecated keys, inserts every missing default and repairs
    /// the registry metadata of existing system rows, without touching their values, in one
    /// transaction. Run it after the migrations and before the runtime starts.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::InvalidRegistry`] when the registry's defaults do not
    /// normalize, and [`SystemConfigStoreError::Database`] when a statement fails.
    pub async fn ensure_defaults(&self) -> Result<SeedReport> {
        let config = self.config;
        let seeds = config
            .registry
            .default_seed_records()
            .map_err(SystemConfigStoreError::InvalidRegistry)?;
        let report = transaction::with_transaction(&self.db, async |txn| {
            ensure_defaults_in(txn, config, seeds).await
        })
        .await?;
        // Logged after the commit: a rolled-back seeding changed nothing.
        if report.deprecated_deleted > 0 {
            tracing::info!(
                count = report.deprecated_deleted,
                keys = ?config.deprecated_keys,
                "deleted deprecated system config keys"
            );
        }
        if report.inserted > 0 {
            tracing::info!(
                count = report.inserted,
                "initialized default configuration items"
            );
        }
        Ok(report)
    }

    /// Inserts a system row with `value` when none exists. `value` is written verbatim; unlike
    /// [`Self::ensure_defaults`] it is not taken from the registry's defaults.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::UnregisteredSystemKey`] when the registry does not declare the
    /// key, and [`SystemConfigStoreError::Database`] when the insert fails.
    pub async fn ensure_system_value_if_missing(&self, key: &str, value: &str) -> Result<Seeded> {
        let definition = self.config.registry.get(key).ok_or_else(|| {
            SystemConfigStoreError::UnregisteredSystemKey {
                key: key.to_owned(),
            }
        })?;
        let row = system_row(definition, value.to_owned(), Utc::now(), None);
        Ok(if insert_do_nothing(&self.db, row).await? {
            Seeded::Inserted
        } else {
            Seeded::AlreadyPresent
        })
    }
}

async fn find_model<C: ConnectionTrait>(db: &C, key: &str) -> Result<Option<Model>> {
    Entity::find()
        .filter(Column::Key.eq(key))
        .one(db)
        .await
        .map_err(database)
}

/// Locks the row with `key` until `txn` ends and returns it as read under the lock (see
/// [`SystemConfigStore::lock_key_in`]); `None` when no row has the key.
async fn lock_row(txn: &DatabaseTransaction, key: &str) -> Result<Option<Model>> {
    if txn.get_database_backend() == DatabaseBackend::Sqlite {
        let updated = Entity::update_many()
            .col_expr(Column::Key, Expr::col(Column::Key))
            .filter(Column::Key.eq(key))
            .exec(txn)
            .await
            .map_err(database)?
            .rows_affected;
        if updated == 0 {
            return Ok(None);
        }
        find_model(txn, key).await
    } else {
        Entity::find()
            .filter(Column::Key.eq(key))
            .one_for_update(txn)
            .await
            .map_err(database)
    }
}

/// What [`insert_or_lock`] found.
enum InsertOrLock {
    /// The row was inserted.
    Inserted,
    /// A row with the key existed; it is locked until the transaction ends.
    Locked(Model),
}

/// Inserts `row` unless its key exists, in which case it locks the existing row. A row deleted
/// between the insert attempt and the lock (a concurrent delete that held it) gets one more
/// insert attempt.
async fn insert_or_lock(
    txn: &DatabaseTransaction,
    row: impl Fn() -> ActiveModel,
    key: &str,
) -> Result<InsertOrLock> {
    for _ in 0..2 {
        if insert_do_nothing(txn, row()).await? {
            return Ok(InsertOrLock::Inserted);
        }
        if let Some(existing) = lock_row(txn, key).await? {
            return Ok(InsertOrLock::Locked(existing));
        }
    }
    Err(key_not_found(key))
}

async fn upsert_row(
    txn: &DatabaseTransaction,
    registry: &'static ConfigRegistry,
    request: SystemConfigUpsert<'_>,
) -> Result<SystemConfigEntry> {
    let now = Utc::now();
    let definition = registry.get(request.key);
    if definition.is_some() && request.sensitivity.is_some() {
        return Err(SystemConfigStoreError::SensitivityOnSystemKey {
            key: request.key.to_owned(),
        });
    }
    let new_row = || {
        definition.map_or_else(
            || {
                custom_row(
                    request.key,
                    request.value.to_owned(),
                    request.visibility.unwrap_or_default(),
                    request.sensitivity == Some(ConfigSensitivity::Sensitive),
                    now,
                    request.updated_by,
                )
            },
            |definition| {
                system_row(
                    definition,
                    request.value.to_owned(),
                    now,
                    request.updated_by,
                )
            },
        )
    };
    let existing = match insert_or_lock(txn, new_row, request.key).await? {
        InsertOrLock::Inserted => {
            return find_model(txn, request.key)
                .await?
                .map(Model::into_entry)
                .ok_or_else(|| key_not_found(request.key));
        }
        InsertOrLock::Locked(existing) => existing,
    };
    aster_forge_db::pause_point!("system_config_upsert.after_lock");
    let custom = definition.is_none() && existing.source == ConfigSource::Custom;
    if !custom && request.sensitivity.is_some() {
        return Err(SystemConfigStoreError::SensitivityOnSystemKey {
            key: request.key.to_owned(),
        });
    }
    if existing.is_sensitive && request.sensitivity == Some(ConfigSensitivity::NotSensitive) {
        return Err(SystemConfigStoreError::SensitivityRemoval {
            key: request.key.to_owned(),
        });
    }
    let mut active: ActiveModel = existing.into();
    active.value = Set(request.value.to_owned());
    if custom {
        if let Some(visibility) = request.visibility {
            active.visibility = Set(visibility);
        }
        if request.sensitivity == Some(ConfigSensitivity::Sensitive) {
            active.is_sensitive = Set(true);
        }
    }
    // Taken under the lock: a writer that waited never stamps a time before the one it follows.
    active.updated_at = Set(Utc::now());
    active.updated_by = Set(request.updated_by);
    Ok(active.update(txn).await.map_err(database)?.into_entry())
}

async fn ensure_defaults_in(
    txn: &DatabaseTransaction,
    config: SystemConfigStoreConfig,
    seeds: Vec<ConfigSeedRecord>,
) -> Result<SeedReport> {
    // Keys compare byte for byte, so only the listed spellings are deleted.
    let deprecated_deleted = if config.deprecated_keys.is_empty() {
        0
    } else {
        Entity::delete_many()
            .filter(Column::Key.is_in(config.deprecated_keys.iter().copied()))
            .exec(txn)
            .await
            .map_err(database)?
            .rows_affected
    };

    let mut inserted = 0;
    let now = Utc::now();
    for seed in seeds {
        let Some(definition) = config.registry.get(&seed.key) else {
            // Seeds come from the registry, so every seed key is registered.
            continue;
        };
        let existing =
            match insert_or_lock(txn, || seed_row(seed.clone(), now), definition.key).await? {
                InsertOrLock::Inserted => {
                    inserted += 1;
                    continue;
                }
                InsertOrLock::Locked(existing) => existing,
            };
        // Only the registry's metadata changes; the stored value stays. A custom row the registry
        // takes over keeps its sensitivity: its value was redacted and stays redacted.
        let is_sensitive = definition.is_sensitive
            || (existing.source == ConfigSource::Custom && existing.is_sensitive);
        let mut active: ActiveModel = existing.into();
        active.source = Set(ConfigSource::System);
        active.value_type = Set(definition.value_type);
        active.requires_restart = Set(definition.requires_restart);
        active.is_sensitive = Set(is_sensitive);
        active.visibility = Set(definition.visibility);
        active.category = Set(definition.category.to_owned());
        active.description = Set(definition.description.to_owned());
        active.update(txn).await.map_err(database)?;
    }
    Ok(SeedReport {
        inserted,
        deprecated_deleted,
    })
}

fn key_not_found(key: &str) -> SystemConfigStoreError {
    SystemConfigStoreError::KeyNotFound {
        key: key.to_owned(),
    }
}

/// Inserts `row` unless its key exists; returns whether it inserted.
async fn insert_do_nothing<C: ConnectionTrait>(db: &C, row: ActiveModel) -> Result<bool> {
    match Entity::insert(row)
        .on_conflict_do_nothing_on([Column::Key])
        .exec(db)
        .await
        .map_err(database)?
    {
        TryInsertResult::Inserted(_) => Ok(true),
        TryInsertResult::Conflicted => Ok(false),
        TryInsertResult::Empty => Err(DbError::database_operation(
            "system config insert produced an empty insert result",
        )
        .into()),
    }
}

fn system_row(
    definition: &ConfigDefinition,
    value: String,
    now: DateTime<Utc>,
    updated_by: Option<i64>,
) -> ActiveModel {
    ActiveModel {
        key: Set(definition.key.to_owned()),
        value: Set(value),
        value_type: Set(definition.value_type),
        requires_restart: Set(definition.requires_restart),
        is_sensitive: Set(definition.is_sensitive),
        source: Set(ConfigSource::System),
        visibility: Set(definition.visibility),
        namespace: Set(String::new()),
        category: Set(definition.category.to_owned()),
        description: Set(definition.description.to_owned()),
        updated_at: Set(now),
        updated_by: Set(updated_by),
        ..Default::default()
    }
}

fn seed_row(seed: ConfigSeedRecord, now: DateTime<Utc>) -> ActiveModel {
    ActiveModel {
        key: Set(seed.key),
        value: Set(seed.value),
        value_type: Set(seed.value_type),
        requires_restart: Set(seed.requires_restart),
        is_sensitive: Set(seed.is_sensitive),
        source: Set(seed.source),
        visibility: Set(seed.visibility),
        namespace: Set(String::new()),
        category: Set(seed.category),
        description: Set(seed.description),
        updated_at: Set(now),
        updated_by: Set(None),
        ..Default::default()
    }
}

fn custom_row(
    key: &str,
    value: String,
    visibility: ConfigVisibility,
    is_sensitive: bool,
    now: DateTime<Utc>,
    updated_by: Option<i64>,
) -> ActiveModel {
    ActiveModel {
        key: Set(key.to_owned()),
        value: Set(value),
        value_type: Set(ConfigValueType::String),
        requires_restart: Set(false),
        is_sensitive: Set(is_sensitive),
        source: Set(ConfigSource::Custom),
        visibility: Set(visibility),
        namespace: Set(String::new()),
        category: Set(String::new()),
        description: Set(String::new()),
        updated_at: Set(now),
        updated_by: Set(updated_by),
        ..Default::default()
    }
}

#[cfg(all(test, feature = "migrations"))]
mod tests;
