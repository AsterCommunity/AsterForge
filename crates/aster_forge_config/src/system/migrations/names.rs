//! The schema names of `aster_forge_system_config` the frozen entries use. The entity carries the
//! same names as literals; a test pins it to these.

/// Shared system configuration table name.
pub(crate) const TABLE: &str = "aster_forge_system_config";
/// Stable row id column.
pub(crate) const ID: &str = "id";
/// Stable configuration key column.
pub(crate) const KEY: &str = "key";
/// Storage value column.
pub(crate) const VALUE: &str = "value";
/// Storage value type column.
pub(crate) const VALUE_TYPE: &str = "value_type";
/// Restart-required marker column.
pub(crate) const REQUIRES_RESTART: &str = "requires_restart";
/// Sensitive-value marker column.
pub(crate) const IS_SENSITIVE: &str = "is_sensitive";
/// System/custom source column.
pub(crate) const SOURCE: &str = "source";
/// Consumer visibility column.
pub(crate) const VISIBILITY: &str = "visibility";
/// Optional product namespace column.
pub(crate) const NAMESPACE: &str = "namespace";
/// Product category column.
pub(crate) const CATEGORY: &str = "category";
/// Product description column.
pub(crate) const DESCRIPTION: &str = "description";
/// Last update timestamp column.
pub(crate) const UPDATED_AT: &str = "updated_at";
/// Optional actor user id column.
pub(crate) const UPDATED_BY: &str = "updated_by";
/// Unique index name for configuration keys.
pub(crate) const KEY_UNIQUE_INDEX: &str = "idx_aster_forge_system_config_key_unique";

/// Single-row dependency-validator lock table name. A dependency-validated write locks its
/// singleton row first, so writes to different dependency keys serialize across transactions.
pub(crate) const LOCK_TABLE: &str = "aster_forge_system_config_lock";
/// Generated id of the lock row (the `MySQL` generated-key insert form locks an existing row
/// exclusively on a duplicate key).
pub(crate) const LOCK_ID: &str = "id";
/// Stable name of the lock row.
pub(crate) const LOCK_NAME: &str = "name";
/// Unique index name for the lock row's name.
pub(crate) const LOCK_NAME_UNIQUE_INDEX: &str = "idx_aster_forge_system_config_lock_name_unique";
