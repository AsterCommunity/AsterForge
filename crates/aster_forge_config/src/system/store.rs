//! Database-backed system configuration store (feature `store`).

use aster_forge_api::{CursorPage, IdCursor, PageLimit};
use aster_forge_db::DbError;
use aster_forge_db::clock::{Clock, TxnClock};
use aster_forge_db::lock::{self, Inserted, KeyOrdered, Locked, LockedOne, StampError};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::{self, InTransaction};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimestampProblem;
use chrono::{DateTime, TimeDelta};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};

#[cfg(doc)]
use crate::system::CustomValue;
use crate::system::registry::{ConfigSeedRecord, StoreRegistry};
use crate::{
    ConfigCoreError, ConfigValueProblem,
    system::{
        CheckedValue, ConfigDefinition, ConfigRegistry, ConfigSensitivity, ConfigSource,
        ConfigVisibility, StorageValue, SystemConfigEntry,
    },
};

pub(crate) mod entity;
mod rows;
#[cfg(feature = "test-support")]
mod test_support;

use entity::{ActiveModel, Column, Entity, Model};
use rows::{custom_row, seed_row, system_row};

/// The config domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.config/<entry>`) and [`SystemConfigStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.config");

/// The most rows one [`SystemConfigStore::list_page`] returns.
pub const SYSTEM_CONFIG_PAGE_MAX_LIMIT: u64 = 100;

/// The longest value a config row stores, in bytes: what a `MySQL` `text` holds (`PostgreSQL` and
/// `SQLite` hold more, and every backend refuses past it alike). A longer value is refused with
/// [`SystemConfigStoreError::ValueTooLarge`] before it is written; a registry default over it is
/// [`SystemConfigStoreError::InvalidRegistry`]. The one exception: a stored value already over it
/// (a legacy row on `PostgreSQL` or `SQLite`) that [`SystemConfigStore::rewrite_value_in`] leaves
/// unchanged is no write and no error. The legacy `system_config` import refuses such a row.
pub const SYSTEM_CONFIG_VALUE_MAX_BYTES: usize = 65_535;

/// Errors returned by [`SystemConfigStore`]. Match on the variant; the display text is for logs.
#[derive(Debug, thiserror::Error)]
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
    /// The store's registry does not declare the system key a rewrite names. Nothing was
    /// written.
    #[error("system config key '{key}' is not registered")]
    UnregisteredSystemKey {
        /// The unregistered key.
        key: String,
    },
    /// A checked value whose check was not the store's: another registry checked it, under a
    /// key this one does not declare or against another definition of the same key (whose type
    /// may refuse it). Nothing was written.
    #[error("the value of config '{key}' was checked by another registry")]
    ForeignCheckedValue {
        /// The value's key.
        key: String,
    },
    /// A custom value for a key the store's registry declares: a registered setting is written
    /// only checked. Nothing was written.
    #[error("config '{key}' is registered and cannot be written as a custom key")]
    RegisteredKeyAsCustom {
        /// The registered key.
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
    /// The value is longer than a config row stores ([`SYSTEM_CONFIG_VALUE_MAX_BYTES`]), refused
    /// before it is written, on every backend alike. Nothing was written.
    #[error("the value of config '{key}' is longer than {max_bytes} bytes")]
    ValueTooLarge {
        /// The value's key.
        key: String,
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The registry's defaults are invalid (a setting's write check or a dependency validator
    /// rejected one).
    #[error("the config registry's defaults are invalid")]
    InvalidRegistry(#[source] ConfigCoreError),
    /// The store's registry refused a value: a write that passes a storage string
    /// ([`SystemConfigStore::rewrite_value_in`],
    /// [`SystemConfigStore::ensure_system_value_if_missing`]), or an upsert of a key with a
    /// dependency validator whose in-transaction re-check fails
    /// ([`SystemConfigStore::upsert`] / [`SystemConfigStore::upsert_in`]). The source names the
    /// key and the rule, never the value. Roll the transaction back (or nothing was written): a
    /// refused write commits nothing.
    #[error("the config registry refused the value")]
    RefusedValue(#[source] ConfigCoreError),
    /// The clock, read under the row's lock for an update, reads a time no backend stores
    /// (a `Clock` reading). Nothing was written by that step.
    #[error("the clock is outside the range the system config store can write")]
    Clock(#[source] TimestampProblem),
    /// **A row was written**, then setting its `updated_at` failed ([`StampError`]). Return the
    /// error so the transaction rolls back; a row committed anyway keeps its placeholder time,
    /// the Unix epoch.
    #[error("a system config row was written, then setting its time failed")]
    AfterInsert(#[source] StampError),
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

/// A write of one value.
#[derive(Clone, Debug)]
pub struct SystemConfigUpsert {
    /// The key and the value, as the registry made them: a registered setting's checked value or
    /// a custom key's value.
    pub value: StorageValue,
    /// Visibility for a custom key (system keys take the registry's); `None` keeps the stored
    /// one, or `private` for a new row.
    pub visibility: Option<ConfigVisibility>,
    /// Sensitivity for a custom key (system keys take the registry's; setting one is refused);
    /// `None` keeps the stored one, or not sensitive for a new row. It can only be added.
    pub sensitivity: Option<ConfigSensitivity>,
    /// The actor recorded as the last updater.
    pub updated_by: Option<i64>,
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

/// What [`SystemConfigStore::rewrite_value_in`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueRewrite {
    /// The rewritten value was checked and written.
    Rewritten,
    /// The row holds the value the rewrite produced (after normalization): nothing was written.
    AlreadyStored,
    /// The rewrite returned `None` for the stored value: nothing was written.
    Declined,
    /// `key` has no row: nothing was written.
    NoRow,
}

/// The product inputs of [`SystemConfigStore`]: its registry and the system keys it no longer
/// declares.
#[derive(Clone, Copy, Debug)]
pub struct SystemConfigStoreConfig {
    registry: &'static dyn StoreRegistry,
    deprecated_keys: &'static [&'static str],
}

impl SystemConfigStoreConfig {
    /// The product's registry and the deprecated system keys [`SystemConfigStore::ensure_defaults`]
    /// deletes.
    #[must_use]
    pub const fn new<R: 'static>(
        registry: &'static ConfigRegistry<R>,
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
/// Built once at startup with `ForgeStore::connect(&ready, SystemConfigStoreConfig::new(..))`
/// from the `ForgeReady` that `aster_forge_db_migration::run_product_migrations` (with
/// `aster_forge_config::system::migrations()` extended) or a `SchemaPreflight` requiring this store
/// returns, then cloned where it is needed (clones share the pool). Reads and the non-transactional
/// writes use that connection; a store connected from a reader's `ForgeReady` reads through the
/// reader. Writes that must commit with product data take the product's transaction (`_in`).
///
/// There is no other constructor, and the entity is not public:
///
/// ```compile_fail,E0599
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_config::system::SystemConfigStore {
///     aster_forge_config::system::SystemConfigStore::new(db)
/// }
/// ```
///
/// ```compile_fail,E0425
/// let _ = aster_forge_config::system::Entity;
/// ```
///
/// The table `aster_forge_system_config` belongs to this crate's domain ([`DOMAIN`]): system
/// definitions are seeded from a product [`ConfigRegistry`], custom values are scalar strings,
/// public or authenticated custom values can be exposed to clients, and startup repairs system
/// metadata without overwriting stored values. Its entity is crate-private, its migration entries
/// are `crate::system::migrations()` (feature `migrations`), and products reach it only through
/// [`SystemConfigStore`], whose records are [`SystemConfigEntry`]. Product crates still own their
/// definitions, validation callbacks, audit records and API presentation.
///
/// Write boundary (#522): every write takes a value the registry made. A registered setting is
/// written from its [`CheckedValue`], which only its write check
/// ([`ConfigRegistry::normalize_value`]) makes; a custom key from its [`CustomValue`], which the
/// registry refuses for a registered key; the request path gets either from
/// [`ConfigRegistry::value_to_storage_for_key`] as a [`StorageValue`]. So a value a setting's type
/// refuses never reaches the table, and the next start never refuses one a write stored. A
/// setting stored sealed ([`SealedSecret`](crate::system::SealedSecret)) takes only an
/// envelope, and the request path refuses it (see [`ConfigRegistry::normalize_value`]). The
/// store writes the value's text as it is, after checking that its own registry made it: a
/// checked value carries the [`RegistryId`](crate::system::RegistryId) of the registry that
/// checked it, which must be the store's (pass the store and the writes one registry), and a
/// custom value's key must not be one the registry declares. Anything else is refused. Write and
/// audit in one transaction; update snapshots and publish reload hints only after it commits.
///
/// The check needs a lookup for dependency validators. A request uses the runtime cache: that
/// caller-side dependency check is an early check on the caller's lookup, not a guarantee that
/// the rows hold the same values at commit. Every write therefore re-validates a registered key
/// with a dependency validator after locking its row, with the store's own registry and against
/// the rows of the writing transaction (the same in-transaction check startup seeding
/// ([`Self::ensure_system_value_if_missing`]) and repair ([`Self::rewrite_value_in`]) run,
/// #613): the stored combination is always valid on `SQLite`, `PostgreSQL` and `MySQL`.
///
/// An unchecked write does not compile:
///
/// ```compile_fail,E0308
/// # use aster_forge_config::system::{SystemConfigStore, SystemConfigUpsert};
/// async fn unchecked(store: &SystemConfigStore) {
///     let _ = store
///         .upsert(SystemConfigUpsert {
///             value: "yes",
///             visibility: None,
///             sensitivity: None,
///             updated_by: None,
///         })
///         .await;
/// }
/// ```
///
/// The same write through the check does:
///
/// ```no_run
/// # use aster_forge_config::system::{
/// #     ConfigRegistry, StorageValue, SyncConfigSnapshot, SystemConfigStore, SystemConfigUpsert,
/// # };
/// async fn checked<R>(registry: &ConfigRegistry<R>, store: &SystemConfigStore) {
///     let snapshot = SyncConfigSnapshot::from_configs(store.list_all().await.unwrap());
///     let value: StorageValue = registry.storage_value(&snapshot, "signup_open", "true").unwrap();
///     let _ = store
///         .upsert(SystemConfigUpsert {
///             value,
///             visibility: None,
///             sensitivity: None,
///             updated_by: None,
///         })
///         .await;
/// }
/// ```
///
/// Concurrency: keys compare byte for byte on every backend (`utf8mb4_0900_bin` on `MySQL`), and
/// every write that depends on the stored row (an upsert of an existing key, a delete, a rewrite)
/// locks that row first, as [`SystemConfigStore::lock_key_in`] does, and decides on the locked
/// row. A concurrent writer waits for the transaction instead of being overwritten by a decision
/// made on an older read.
#[derive(Clone, Debug)]
pub struct SystemConfigStore {
    db: DatabaseConnection,
    /// Read only after a lock ([`Clock`]): an inserted row's or a locked row's `updated_at`.
    clock: Clock,
    config: SystemConfigStoreConfig,
}

impl ForgeStore for SystemConfigStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = SystemConfigStoreConfig;

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<Entity>()]
    }

    fn assemble(proof: Verified<Self>, config: SystemConfigStoreConfig) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock, config }
    }
}

/// [`SystemConfigStore::list_all`], for the config-sync subscription's periodic check. Use a store connected to the writer: a lagging replica hides a
/// committed change.
#[async_trait::async_trait]
impl crate::system::AsyncConfigStore for SystemConfigStore {
    async fn load_all(&self) -> crate::Result<Vec<SystemConfigEntry>> {
        self.list_all().await.map_err(ConfigCoreError::store)
    }
}

impl SystemConfigStore {
    /// Every row, by ascending id, read through the store's connection outside any transaction.
    ///
    /// Inside a transaction, read with [`Self::list_all_in`] instead: this read takes another
    /// connection from the pool, so it does not see the transaction's uncommitted writes, and on
    /// `SQLite`, when the store is connected to the writer (whose pool is one connection), it
    /// waits for the connection the transaction holds: it cannot run while the transaction is open, and fails once the pool's acquire
    /// timeout runs out.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when the query fails.
    pub async fn list_all(&self) -> Result<Vec<SystemConfigEntry>> {
        list_entries(&self.db).await
    }

    /// Every row, by ascending id, read inside the caller's transaction `txn`, its own uncommitted
    /// writes included. The read takes no lock: on `PostgreSQL` and `MySQL` another transaction
    /// can change a row before `txn` commits. To decide on a row's value and write, lock it
    /// with [`Self::lock_key_in`]. (On `SQLite` a write transaction holds the database writer
    /// lock from its `BEGIN`, so no other writer changes anything before it ends.)
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when the query fails.
    pub async fn list_all_in(&self, txn: &impl InTransaction) -> Result<Vec<SystemConfigEntry>> {
        list_entries(txn).await
    }

    /// One page by ascending id, after `cursor` (`None` for the first page): at most `limit`
    /// rows, and at most [`SYSTEM_CONFIG_PAGE_MAX_LIMIT`]. Pass the previous page's
    /// `next_cursor`; it is `None` on the last page.
    ///
    /// The total and the page are read in one read-only snapshot
    /// (`aster_forge_db::transaction::with_read_snapshot`), so they describe the same committed
    /// state: a row written concurrently is in both or in neither.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when a query fails.
    pub async fn list_page(
        &self,
        limit: PageLimit,
        cursor: Option<&IdCursor>,
    ) -> Result<CursorPage<SystemConfigEntry, IdCursor>> {
        let limit = limit.at_most(SYSTEM_CONFIG_PAGE_MAX_LIMIT);
        let mut page = Entity::find().order_by_asc(Column::Id);
        if let Some(cursor) = cursor {
            page = page.filter(Column::Id.gt(cursor.id));
        }
        let page = page.limit(limit.overfetch());
        transaction::with_read_snapshot(&self.db, async |snapshot| {
            let total = Entity::find().count(snapshot).await.map_err(database)?;
            // Test hook: a write committed here must not reach the page read below.
            aster_forge_db::pause_point!("system_config_page.after_count");
            let items = page
                .all(snapshot)
                .await
                .map_err(database)?
                .into_iter()
                .map(Model::into_entry)
                .collect();
            Ok(CursorPage::from_overfetch(items, total, limit, |last| {
                IdCursor { id: last.id }
            }))
        })
        .await
    }

    /// The row with `key`, read through the store's connection outside any transaction. Inside
    /// a transaction, read with [`Self::find_in`] (see [`Self::list_all`] for why).
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when the query fails.
    pub async fn find(&self, key: &str) -> Result<Option<SystemConfigEntry>> {
        find_entry(&self.db, key).await
    }

    /// The row with `key`, read inside the caller's transaction `txn`, its own uncommitted writes
    /// included, without a lock (see [`Self::list_all_in`]; to decide on the value and write,
    /// use [`Self::lock_key_in`]).
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::Database`] when the query fails.
    pub async fn find_in(
        &self,
        txn: &impl InTransaction,
        key: &str,
    ) -> Result<Option<SystemConfigEntry>> {
        find_entry(txn, key).await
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
    /// the lock, as the lock's witness: it dereferences to the [`SystemConfigEntry`], and the
    /// product reads its `aster_forge_db::clock::Clock` with it (`clock.now(&locked)`) for a
    /// decision that depends on time as well (#404).
    ///
    /// Config rows are the lock carrier for decisions that depend on their value (registration,
    /// a signature key, a concurrency limit): the returned row is the value to decide on, current
    /// as of the lock (a waiter sees what the previous holder committed). `PostgreSQL` and
    /// `MySQL` take `SELECT … FOR UPDATE`. `SQLite` has no row locks: Forge's write transactions
    /// begin `IMMEDIATE` (`aster_forge_db::transaction`), so the transaction holds the database
    /// writer lock from its `BEGIN` and a second writer, in this process or another, waits at its
    /// own `BEGIN` on `busy_timeout`. The lock also runs a no-op `UPDATE` of the row, so it holds
    /// whatever way the transaction began.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::KeyNotFound`] when no row has the key, and
    /// [`SystemConfigStoreError::Database`] when the lock fails (a lock wait timeout included).
    pub async fn lock_key_in<'t>(
        &self,
        txn: &'t impl InTransaction,
        key: &str,
    ) -> Result<Locked<'t, SystemConfigEntry>> {
        match lock_row(txn, key).await? {
            LockedOne::Found(row) => Ok(row.map(Model::into_entry)),
            LockedOne::Absent => Err(key_not_found(key)),
        }
    }

    /// Writes one value in the product's transaction and returns the row.
    ///
    /// A registered key gets the registry's metadata on insert; any other key is a custom
    /// `string` row. `request.value` is a value the store's own registry made (see
    /// [`SystemConfigStore`]'s write boundary); its dependency validator ran earlier, against
    /// the caller's lookup (an early check). After the row is locked (whether it was inserted
    /// or already existed), a registered key with a dependency validator is checked again by
    /// the store's own registry against the rows of `txn`, so a value another transaction
    /// committed since the caller's lookup cannot leave an invalid combination stored. A
    /// refusal is [`SystemConfigStoreError::RefusedValue`]; the caller must roll its
    /// transaction back, which removes an inserted row and leaves an existing row unchanged.
    /// Neither commits nor updates snapshots: do that after the commit.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::ValueTooLarge`] for a value over
    /// [`SYSTEM_CONFIG_VALUE_MAX_BYTES`], [`SystemConfigStoreError::ForeignCheckedValue`] for a
    /// checked value another registry made and [`SystemConfigStoreError::RegisteredKeyAsCustom`]
    /// for a custom value of a key the store's registry declares, all before any statement;
    /// [`SystemConfigStoreError::RefusedValue`] when the registry's dependency validator refuses
    /// the value against the rows of `txn`; [`SystemConfigStoreError::SensitivityOnSystemKey`]
    /// and [`SystemConfigStoreError::SensitivityRemoval`] for a refused sensitivity;
    /// [`SystemConfigStoreError::KeyNotFound`] when the row vanished twice between the insert
    /// attempt and the lock; [`SystemConfigStoreError::Database`] when a statement fails.
    pub async fn upsert_in(
        &self,
        txn: &impl InTransaction,
        request: SystemConfigUpsert,
    ) -> Result<SystemConfigEntry> {
        upsert_row(txn, &self.clock, self.config.registry, request).await
    }

    /// [`Self::upsert_in`] in a transaction of its own on the store's connection. That
    /// transaction rolls back on any error, so a refused value leaves nothing written.
    ///
    /// # Errors
    ///
    /// As [`Self::upsert_in`].
    pub async fn upsert(&self, request: SystemConfigUpsert) -> Result<SystemConfigEntry> {
        let (clock, registry) = (&self.clock, self.config.registry);
        transaction::with_transaction(&self.db, async |txn| {
            upsert_row(txn, clock, registry, request).await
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
    pub async fn delete_custom_in(&self, txn: &impl InTransaction, key: &str) -> Result<()> {
        let LockedOne::Found(existing) = lock_row(txn, key).await? else {
            return Err(key_not_found(key));
        };
        let existing = existing.into_row();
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
    /// new one, for startup normalization of a stored format, and says what it did
    /// ([`ValueRewrite`]). `rewrite`
    /// sees the locked row's value, so a value committed concurrently is never overwritten with
    /// the rewrite of an older one, and returns the new value in storage form. The store checks it
    /// with its registry ([`ConfigRegistry::normalize_value`]) in `txn`, against the rows of `txn`
    /// when the setting has a dependency validator, and a refusal is an error (#613): a repair
    /// never writes a value its registry refuses, and the product learns why. This in-transaction
    /// check is the authoritative one; the caller-side dependency check `normalize_value` runs
    /// for requests is only an early check against the caller's lookup, and the same lock- and
    /// transaction-scoped re-check guards [`Self::upsert`] / [`Self::upsert_in`].
    ///
    /// A repair's dependency validators read the stored rows, and a row still in its legacy form
    /// reads as that form: repair a setting another one's validator depends on first.
    ///
    /// `updated_at` and `updated_by` stay unchanged: a format rewrite does not change the value's
    /// meaning, so the admin UI and audit keep showing the last real editor.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::UnregisteredSystemKey`] when the store's registry does not
    /// declare `key` (before any statement), [`SystemConfigStoreError::RefusedValue`] when the
    /// registry refuses the rewritten value and [`SystemConfigStoreError::ValueTooLarge`] when the
    /// rewritten value differs from the stored one and is over [`SYSTEM_CONFIG_VALUE_MAX_BYTES`]
    /// (nothing is written either way), and [`SystemConfigStoreError::Database`] when a statement
    /// fails. A missing row is not an error: nothing is rewritten; neither is a stored value the
    /// rewrite leaves unchanged, whatever its length.
    pub async fn rewrite_value_in(
        &self,
        txn: &impl InTransaction,
        key: &str,
        rewrite: impl FnOnce(&str) -> Option<String>,
    ) -> Result<ValueRewrite> {
        let registry = self.config.registry;
        if registry.get(key).is_none() {
            return Err(SystemConfigStoreError::UnregisteredSystemKey {
                key: key.to_owned(),
            });
        }
        let LockedOne::Found(existing) = lock_row(txn, key).await? else {
            return Ok(ValueRewrite::NoRow);
        };
        let existing = existing.into_row();
        aster_forge_db::pause_point!("system_config_rewrite.after_lock");
        let Some(rewritten) = rewrite(&existing.value) else {
            return Ok(ValueRewrite::Declined);
        };
        let value = check_in(txn, registry, key, &rewritten)
            .await?
            .into_stored();
        if value == existing.value {
            return Ok(ValueRewrite::AlreadyStored);
        }
        // After the unchanged return: a stored value already over the cap (a legacy row on
        // `PostgreSQL` or `SQLite`) that normalizes to itself is no rewrite and no startup failure.
        check_value_size(key, &value)?;
        // One row by its primary key, under the lock `lock_row` took in this transaction: only
        // the value changes (`updated_at` and `updated_by` stay `Unchanged`).
        let mut active: ActiveModel = existing.into();
        active.value = Set(value);
        active.update(txn).await.map_err(database)?;
        Ok(ValueRewrite::Rewritten)
    }

    /// Startup seeding: deletes the deprecated keys, inserts every missing default and repairs
    /// the registry metadata of existing system rows, without touching their values, in one
    /// transaction. Run it after the migrations and before the runtime starts.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::InvalidRegistry`] when the registry's defaults do not normalize
    /// or one is over [`SYSTEM_CONFIG_VALUE_MAX_BYTES`] (its source is
    /// [`ConfigValueProblem::TooLarge`] for that key: a registry mistake, not a caller's value),
    /// before the transaction: nothing is written; [`SystemConfigStoreError::Database`] when a
    /// statement fails.
    pub async fn ensure_defaults(&self) -> Result<SeedReport> {
        let (clock, config) = (&self.clock, self.config);
        let seeds = config
            .registry
            .default_seed_records()
            .map_err(SystemConfigStoreError::InvalidRegistry)?;
        // A default over the cap is the registry's mistake, not a caller's value.
        if let Some(seed) = seeds
            .iter()
            .find(|seed| seed.value.len() > SYSTEM_CONFIG_VALUE_MAX_BYTES)
        {
            return Err(SystemConfigStoreError::InvalidRegistry(
                ConfigCoreError::invalid_value_of(
                    &seed.key,
                    ConfigValueProblem::TooLarge {
                        max_bytes: SYSTEM_CONFIG_VALUE_MAX_BYTES,
                    },
                ),
            ));
        }
        let report = transaction::with_transaction(&self.db, async |txn| {
            ensure_defaults_in(txn, clock, config, seeds).await
        })
        .await?;
        // Logged after the commit: a rolled-back seeding changed nothing.
        if report.deprecated_deleted > 0 {
            aster_forge_logging::info!(
                deleted = report.deprecated_deleted,
                "deleted deprecated system config keys"
            );
        }
        if report.inserted > 0 {
            aster_forge_logging::info!(
                inserted = report.inserted,
                "initialized default configuration items"
            );
        }
        Ok(report)
    }

    /// Inserts the system row of `key` with `value` (storage form) when none exists, in its own
    /// transaction, and dates it from the store's clock after the insert (like every inserted
    /// row, #286). Unlike [`Self::ensure_defaults`] the value is not the registry's default but
    /// one the product chose (from its static configuration). The store checks it with its
    /// registry in the same transaction (#613), reading the stored rows only when the setting has
    /// a dependency validator: a single seed needs no read of the whole table first.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::UnregisteredSystemKey`] when the store's registry does not
    /// declare `key` (before any statement), [`SystemConfigStoreError::RefusedValue`] when it
    /// refuses `value` and [`SystemConfigStoreError::ValueTooLarge`] when the stored form of
    /// `value` is over [`SYSTEM_CONFIG_VALUE_MAX_BYTES`] (nothing is written either way),
    /// [`SystemConfigStoreError::AfterInsert`] when the
    /// inserted row could not be dated (the transaction rolled back, nothing was written), and
    /// [`SystemConfigStoreError::Database`] when a statement fails.
    pub async fn ensure_system_value_if_missing(&self, key: &str, value: &str) -> Result<Seeded> {
        let registry = self.config.registry;
        let Some(definition) = registry.get(key) else {
            return Err(SystemConfigStoreError::UnregisteredSystemKey {
                key: key.to_owned(),
            });
        };
        let clock = &self.clock;
        transaction::with_transaction(&self.db, async |txn| {
            let value = check_in(txn, registry, key, value).await?.into_stored();
            check_value_size(key, &value)?;
            // A placeholder: an inserted row gets its time from `stamp`, after the insert.
            let row = system_row(definition, value, DateTime::UNIX_EPOCH, None);
            match lock::insert_locked(txn, row).await.map_err(database)? {
                Some(inserted) => {
                    stamp(clock, inserted).await?;
                    Ok(Seeded::Inserted)
                }
                None => Ok(Seeded::AlreadyPresent),
            }
        })
        .await
    }
}

/// Refuses a value longer than a config row stores ([`SYSTEM_CONFIG_VALUE_MAX_BYTES`]).
fn check_value_size(key: &str, value: &str) -> Result<()> {
    if value.len() > SYSTEM_CONFIG_VALUE_MAX_BYTES {
        return Err(SystemConfigStoreError::ValueTooLarge {
            key: key.to_owned(),
            max_bytes: SYSTEM_CONFIG_VALUE_MAX_BYTES,
        });
    }
    Ok(())
}

/// `value` of the registered `key`, checked by `registry` in `txn`: against the rows of `txn` when
/// the setting has a dependency validator, which reads them, and against no rows otherwise. This
/// is the store's authoritative check: startup seeding and repair use it, and `upsert` re-runs it
/// after the row's lock for a dependency-validated key so the stored combination is always valid
/// in the writing transaction. The caller-side check in
/// [`ConfigRegistry::normalize_value`](crate::system::ConfigRegistry::normalize_value) is an early
/// check against the caller's lookup, not a substitute for this one.
async fn check_in(
    txn: &impl InTransaction,
    registry: &dyn StoreRegistry,
    key: &str,
    value: &str,
) -> Result<CheckedValue> {
    let rows = if registry.has_dependency_validator(key) {
        list_entries(txn).await?
    } else {
        Vec::new()
    };
    registry
        .check(rows, key, value)
        .map_err(SystemConfigStoreError::RefusedValue)
}

/// Every row by ascending id on `db`: the store's connection or the caller's transaction.
async fn list_entries<C: ConnectionTrait>(db: &C) -> Result<Vec<SystemConfigEntry>> {
    Ok(Entity::find()
        .order_by_asc(Column::Id)
        .all(db)
        .await
        .map_err(database)?
        .into_iter()
        .map(Model::into_entry)
        .collect())
}

/// The row with `key` on `db`: the store's connection or the caller's transaction.
async fn find_entry<C: ConnectionTrait>(db: &C, key: &str) -> Result<Option<SystemConfigEntry>> {
    Ok(Entity::find()
        .filter(Column::Key.eq(key))
        .one(db)
        .await
        .map_err(database)?
        .map(Model::into_entry))
}

/// Locks the row with `key` until `txn` ends and returns it as read under the lock (see
/// [`SystemConfigStore::lock_key_in`]): on `SQLite` a no-op `UPDATE` first, so the lock holds
/// whatever way the caller's transaction began.
async fn lock_row<'t>(txn: &'t impl InTransaction, key: &str) -> Result<LockedOne<'t, Model>> {
    lock::touch_one_for_update::<Entity>(
        txn,
        Condition::all().add(Column::Key.eq(key)),
        Column::Key,
    )
    .await
    .map_err(database)
}

/// What [`insert_or_lock`] found: either way the row is locked until the transaction ends.
enum InsertOrLock<'t> {
    /// The row was inserted, with the epoch as its `updated_at` until it is stamped.
    Inserted(Inserted<'t, Entity>),
    /// A row with the key existed.
    Locked(Locked<'t, Model>),
}

/// Inserts `row` unless its key exists, in which case it locks the existing row. A row deleted
/// between the insert attempt and the lock (a concurrent delete that held it) gets one more
/// insert attempt. `row` carries the epoch as `updated_at`: the clock is read only once this
/// returns, after the insert or the lock (D1).
async fn insert_or_lock<'t>(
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
async fn stamp(clock: &TxnClock, inserted: Inserted<'_, Entity>) -> Result<()> {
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

async fn upsert_row(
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
    let existing = insert_or_lock(txn, new_row, key).await?;
    // The value's dependency validator ran earlier against the caller's lookup (usually the
    // runtime snapshot). Re-check after the row is locked, against the rows of this transaction:
    // another transaction may have committed a value since the caller's lookup, and two upserts
    // of dependency-validated keys could otherwise each pass on an old read and commit a
    // combination neither check saw whole.
    if registry.has_dependency_validator(key) {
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

/// Deletes the rows of `keys` in `txn`, in primary-key order, and returns how many it deleted.
async fn delete_retired_keys(
    txn: &impl InTransaction,
    keys: &'static [&'static str],
) -> Result<u64> {
    if keys.is_empty() {
        return Ok(0);
    }
    KeyOrdered::rows(Entity::find().filter(Column::Key.is_in(keys.iter().copied())))
        .delete(txn)
        .await
        .map_err(database)
}

async fn ensure_defaults_in(
    txn: &impl InTransaction,
    clock: &TxnClock,
    config: SystemConfigStoreConfig,
    seeds: Vec<ConfigSeedRecord>,
) -> Result<SeedReport> {
    // The retired keys' rows go through `KeyOrdered` (#543): deleted one primary key at a time,
    // in key order. A row's key never changes, so there is nothing to recheck under its lock.
    // Keys compare byte for byte, so only the listed spellings are deleted.
    let deprecated_deleted = delete_retired_keys(txn, config.deprecated_keys).await?;

    let mut inserted: usize = 0;
    for seed in seeds {
        let Some(definition) = config.registry.get(&seed.key) else {
            // Seeds come from the registry, so every seed key is registered.
            continue;
        };
        // Each seed reads the clock after its own insert: a seed that waited for another
        // transaction's insert of its key is dated after that wait.
        let existing =
            match insert_or_lock(txn, || seed_row(seed.clone()), definition.key()).await? {
                InsertOrLock::Inserted(row) => {
                    stamp(clock, row).await?;
                    inserted = inserted.saturating_add(1);
                    continue;
                }
                InsertOrLock::Locked(existing) => existing.into_row(),
            };
        // Only the registry's metadata changes; the stored value stays. Sensitivity is only ever
        // added: a sensitive row (a custom row the registry took over, on this run or an earlier
        // one) stays sensitive, so a redacted value never starts showing.
        let is_sensitive = definition.is_sensitive() || existing.is_sensitive;
        let mut active: ActiveModel = existing.into();
        active.source = Set(ConfigSource::System);
        active.value_type = Set(definition.value_type());
        active.requires_restart = Set(definition.requires_restart());
        active.is_sensitive = Set(is_sensitive);
        active.visibility = Set(definition.visibility());
        active.category = Set(definition.category().to_owned());
        active.description = Set(definition.description().to_owned());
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

#[cfg(all(test, feature = "migrations"))]
mod tests;
