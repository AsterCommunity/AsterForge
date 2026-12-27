//! Shared `SeaORM` migration coordination and schema helpers for Aster products.
//!
//! Products retain their migration lists, history compatibility policy, table definitions, and
//! data backfills. This crate owns the reusable execution mechanics, migration-only helpers, and
//! the runner of Forge's own migrations: products collect the domains' [`ForgeMigrationSet`]s in
//! [`ForgeMigrations`], and [`run_product_migrations`] runs them in their own history before the
//! product's own and returns the verified `ForgeReady`. Domain crates write their entries with
//! [`CreateForgeTable`] and the frozen [`ddl`] helpers. The [`legacy`] module holds the import
//! mechanics domain crates use to move products off their pre-`aster_forge_` tables. The
//! `test-support` feature (dev-dependencies only) adds `testing`, the identifier and
//! schema-equals-entity checks every domain runs on its entries.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

mod coordination;
mod forge;
pub mod legacy;
mod operator_detail;
mod product;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;

pub use coordination::{
    MigrationFuture, MigrationLockError, MigrationLockOptions, MigrationLockOptionsProblem,
    MigrationLockStep, with_migration_lock,
};
pub use forge::ddl;
pub use forge::{
    AddForgeColumns, AddedColumn, CreateForgeTable, FORGE_ENTRY_NAME_MAX_LEN,
    FORGE_MIGRATION_TABLE, ForeignKeyEnforcement, ForeignKeyViolation, ForeignKeyViolations,
    ForgeForeignKey, ForgeHistory, ForgeIndex, ForgeMigrationSet, ForgeMigrations,
    ForgeMigrationsAssemblyError, ForgeMigrationsError, ForgeMigrationsErrorKind,
    ForgeMigrationsPending, ForgeTableName, PendingProductMigrations, PreflightConnection,
    PreflightError, PreflightFuture, PreflightRefusal, ProductContext, ProductHistory,
    ProductHistoryGap, ProductPreflight, RefusedCheck, UnanchoredProductHistory,
    UnknownForgeMigrations, UnknownProductMigrations, UpgradeFloor, inspect_forge_history,
    inspect_product_history, run_product_migrations,
};
pub use product::byte_exact::{
    ByteExactColumns, ByteExactColumnsError, ByteExactProblem, PreparedByteExact,
};
pub use product::columns::{
    big_integer_primary_key, json_text_column_for_final_schema, utc_date_time_column,
};
pub use product::index::{drop_index_if_exists, rename_mysql_index_if_exists};
#[cfg(feature = "name-key")]
pub use product::name_key::{
    NameKeyCollision, NameKeyColumns, NameKeyColumnsError, NameKeyFill, NameKeyRefusal,
    NameKeyTable, NamedRow,
};
pub use product::plain_identifier::is_plain_identifier;
pub use product::refusal_report::{REFUSAL_REPORT_LINES, RefusalReport};
pub use product::search::{
    SqliteFtsConfig, create_sqlite_fts, drop_sqlite_fts, ensure_postgres_extension,
    mysql_fulltext_index_sql, postgres_drop_index, postgres_trigram_index,
};
