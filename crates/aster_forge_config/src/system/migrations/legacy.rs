//! The legacy (pre-`aster_forge_`) `system_config` table and its import into
//! `aster_forge_system_config` (feature `migrations`).
//!
//! **Frozen.** Before Forge owned the table in its own migration set, products created
//! `system_config` in their own migrations with builders Forge exported. This module keeps those
//! builders and names byte for byte (a test pins their SQL on every backend) for two uses:
//!
//! - products' **already shipped** migrations, which keep producing the legacy table they always
//!   produced (only their import path changed, to this module); and
//! - the source shape of [`import`], which moves the rows into `aster_forge_system_config`.
//!
//! Never change anything here, and never use the builders in new migrations.
//!
//! **Adoption.** A product adopts the Forge table with one ordinary product migration appended to
//! its own list (it runs after the Forge migrations, which `run_product_migrations` always runs
//! first): `import().run(manager)` copies the rows, keeping their ids, and drops the legacy
//! table; on a fresh install the legacy migration creates an empty table and the import drops
//! it. See `aster_forge_db_migration::legacy` for the guarantees of the import and the hard
//! cutover the adoption release needs.
//!
//! TODO(1.0): this module keeps the frozen legacy `system_config` builders and their import for
//! products' shipped migrations, together with `aster_forge_db_migration::legacy`; remove when
//! every product has squashed its migration history into a baseline (#399).

#![expect(
    clippy::disallowed_methods,
    reason = "frozen legacy DDL: these builders reproduce the products' released tables byte for byte, raw column types included (#713)"
)]

use aster_forge_db_migration::legacy::{ByteLimit, LegacyImport};
use sea_orm_migration::sea_orm::DatabaseBackend;
use sea_orm_migration::sea_orm::sea_query::{
    Alias, ColumnDef, Index, IndexCreateStatement, Table, TableCreateStatement, TableDropStatement,
};

use crate::system::SYSTEM_CONFIG_VALUE_MAX_BYTES;

/// Shared system configuration table name.
pub const SYSTEM_CONFIG_TABLE: &str = "system_config";
/// Stable row id column.
pub const SYSTEM_CONFIG_ID_COLUMN: &str = "id";
/// Stable configuration key column.
pub const SYSTEM_CONFIG_KEY_COLUMN: &str = "key";
/// Storage value column.
pub const SYSTEM_CONFIG_VALUE_COLUMN: &str = "value";
/// Storage value type column.
pub const SYSTEM_CONFIG_VALUE_TYPE_COLUMN: &str = "value_type";
/// Restart-required marker column.
pub const SYSTEM_CONFIG_REQUIRES_RESTART_COLUMN: &str = "requires_restart";
/// Sensitive-value marker column.
pub const SYSTEM_CONFIG_IS_SENSITIVE_COLUMN: &str = "is_sensitive";
/// System/custom source column.
pub const SYSTEM_CONFIG_SOURCE_COLUMN: &str = "source";
/// Consumer visibility column.
pub const SYSTEM_CONFIG_VISIBILITY_COLUMN: &str = "visibility";
/// Optional product namespace column.
pub const SYSTEM_CONFIG_NAMESPACE_COLUMN: &str = "namespace";
/// Product category column.
pub const SYSTEM_CONFIG_CATEGORY_COLUMN: &str = "category";
/// Product description column.
pub const SYSTEM_CONFIG_DESCRIPTION_COLUMN: &str = "description";
/// Last update timestamp column.
pub const SYSTEM_CONFIG_UPDATED_AT_COLUMN: &str = "updated_at";
/// Optional actor user id column.
pub const SYSTEM_CONFIG_UPDATED_BY_COLUMN: &str = "updated_by";
/// Unique index name for configuration keys.
pub const SYSTEM_CONFIG_KEY_UNIQUE_INDEX: &str = "idx_system_config_key_unique";

/// Builds the shared `system_config` table creation statement.
#[must_use]
pub fn create_system_config_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(system_config_table())
        .if_not_exists()
        .col(
            ColumnDef::new(system_config_id())
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(system_config_key())
                .string_len(128)
                .not_null(),
        )
        .col(ColumnDef::new(system_config_value()).text().not_null())
        .col(
            ColumnDef::new(system_config_value_type())
                .string_len(32)
                .not_null()
                .default("string"),
        )
        .col(
            ColumnDef::new(system_config_requires_restart())
                .boolean()
                .not_null()
                .default(false),
        )
        .col(
            ColumnDef::new(system_config_is_sensitive())
                .boolean()
                .not_null()
                .default(false),
        )
        .col(
            ColumnDef::new(system_config_source())
                .string_len(16)
                .not_null()
                .default("system"),
        )
        .col(
            ColumnDef::new(system_config_visibility())
                .string_len(16)
                .not_null()
                .default("private"),
        )
        .col(
            ColumnDef::new(system_config_namespace())
                .string_len(64)
                .not_null()
                .default(""),
        )
        .col(
            ColumnDef::new(system_config_category())
                .string_len(64)
                .not_null(),
        )
        .col(
            ColumnDef::new(system_config_description())
                .string_len(512)
                .not_null(),
        )
        .col(utc_datetime_column(backend, system_config_updated_at()).not_null())
        .col(
            ColumnDef::new(system_config_updated_by())
                .big_integer()
                .null(),
        )
        .to_owned()
}

/// Builds the shared `system_config` table drop statement.
#[must_use]
pub fn drop_system_config_table() -> TableDropStatement {
    Table::drop()
        .table(system_config_table())
        .if_exists()
        .to_owned()
}

/// Builds the unique index for stable configuration keys.
#[must_use]
pub fn create_system_config_key_unique_index() -> IndexCreateStatement {
    Index::create()
        .name(SYSTEM_CONFIG_KEY_UNIQUE_INDEX)
        .table(system_config_table())
        .col(system_config_key())
        .unique()
        .if_not_exists()
        .to_owned()
}

/// `system_config` into `aster_forge_system_config`, keeping the ids (the `PostgreSQL` sequence
/// moves past them). A legacy value over [`SYSTEM_CONFIG_VALUE_MAX_BYTES`] (a `PostgreSQL` or
/// `SQLite` `text` holds more) fails the import before anything changes, naming its key, its
/// length and the limit, for the operator to shorten it: the store would refuse every write of
/// it later, and the import never cuts a value. Call [`LegacyImport::run`] from a product migration;
/// [`LegacyImport::from_table`] reads another legacy table name.
#[must_use]
pub fn import() -> LegacyImport {
    LegacyImport::new(
        SYSTEM_CONFIG_TABLE,
        super::names::TABLE,
        &[
            SYSTEM_CONFIG_ID_COLUMN,
            SYSTEM_CONFIG_KEY_COLUMN,
            SYSTEM_CONFIG_VALUE_COLUMN,
            SYSTEM_CONFIG_VALUE_TYPE_COLUMN,
            SYSTEM_CONFIG_REQUIRES_RESTART_COLUMN,
            SYSTEM_CONFIG_IS_SENSITIVE_COLUMN,
            SYSTEM_CONFIG_SOURCE_COLUMN,
            SYSTEM_CONFIG_VISIBILITY_COLUMN,
            SYSTEM_CONFIG_NAMESPACE_COLUMN,
            SYSTEM_CONFIG_CATEGORY_COLUMN,
            SYSTEM_CONFIG_DESCRIPTION_COLUMN,
            SYSTEM_CONFIG_UPDATED_AT_COLUMN,
            SYSTEM_CONFIG_UPDATED_BY_COLUMN,
        ],
        &[SYSTEM_CONFIG_ID_COLUMN],
    )
    .unique_keys(&[&[SYSTEM_CONFIG_KEY_COLUMN]])
    .serial(SYSTEM_CONFIG_ID_COLUMN)
    .byte_limits(&[ByteLimit {
        column: SYSTEM_CONFIG_VALUE_COLUMN,
        max_bytes: SYSTEM_CONFIG_VALUE_MAX_BYTES,
        named_by: SYSTEM_CONFIG_KEY_COLUMN,
    }])
}

fn system_config_table() -> Alias {
    Alias::new(SYSTEM_CONFIG_TABLE)
}

fn system_config_id() -> Alias {
    Alias::new(SYSTEM_CONFIG_ID_COLUMN)
}

fn system_config_key() -> Alias {
    Alias::new(SYSTEM_CONFIG_KEY_COLUMN)
}

fn system_config_value() -> Alias {
    Alias::new(SYSTEM_CONFIG_VALUE_COLUMN)
}

fn system_config_value_type() -> Alias {
    Alias::new(SYSTEM_CONFIG_VALUE_TYPE_COLUMN)
}

fn system_config_requires_restart() -> Alias {
    Alias::new(SYSTEM_CONFIG_REQUIRES_RESTART_COLUMN)
}

fn system_config_is_sensitive() -> Alias {
    Alias::new(SYSTEM_CONFIG_IS_SENSITIVE_COLUMN)
}

fn system_config_source() -> Alias {
    Alias::new(SYSTEM_CONFIG_SOURCE_COLUMN)
}

fn system_config_visibility() -> Alias {
    Alias::new(SYSTEM_CONFIG_VISIBILITY_COLUMN)
}

fn system_config_namespace() -> Alias {
    Alias::new(SYSTEM_CONFIG_NAMESPACE_COLUMN)
}

fn system_config_category() -> Alias {
    Alias::new(SYSTEM_CONFIG_CATEGORY_COLUMN)
}

fn system_config_description() -> Alias {
    Alias::new(SYSTEM_CONFIG_DESCRIPTION_COLUMN)
}

fn system_config_updated_at() -> Alias {
    Alias::new(SYSTEM_CONFIG_UPDATED_AT_COLUMN)
}

fn system_config_updated_by() -> Alias {
    Alias::new(SYSTEM_CONFIG_UPDATED_BY_COLUMN)
}

fn utc_datetime_column(backend: DatabaseBackend, column: Alias) -> ColumnDef {
    let mut definition = ColumnDef::new(column);
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
    )]
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new("datetime(6)"));
        }
        _ => {
            definition.timestamp_with_time_zone();
        }
    }
    definition
}
