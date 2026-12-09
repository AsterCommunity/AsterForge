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
/// Every column, in table order.
#[cfg(test)]
pub(crate) const COLUMNS: &[&str] = &[
    ID,
    KEY,
    VALUE,
    VALUE_TYPE,
    REQUIRES_RESTART,
    IS_SENSITIVE,
    SOURCE,
    VISIBILITY,
    NAMESPACE,
    CATEGORY,
    DESCRIPTION,
    UPDATED_AT,
    UPDATED_BY,
];
