//! Shared `SeaORM` migration coordination and schema helpers for Aster products.
//!
//! Products retain their migration lists, history compatibility policy, table definitions, and
//! data backfills. This crate owns the reusable execution mechanics, migration-only helpers, and
//! the migrations of Forge's own infrastructure tables ([`ForgeMigrator`], with its own history),
//! which [`run_product_migrations`] runs before the product's own. The [`legacy`] module holds the
//! frozen pre-`aster_forge_` table builders and the helpers that import them.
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
mod index;
pub mod legacy;
mod schema;
mod search;

pub use coordination::{
    MigrationFuture, MigrationLockOptions, run_migrator_with_lock, with_migration_lock,
};
pub use forge::{
    FORGE_MIGRATION_TABLE, ForgeHistory, ForgeMigrationsError, ForgeMigrationsPending,
    ForgeMigrator, UnknownForgeMigrations, inspect_forge_history, run_product_migrations,
    verify_forge_migrations_applied,
};
/// Identity of the Forge-owned schema that [`forge_migrations`] creates in this build.
///
/// A hash of the sources and enabled features of this crate and of `aster_forge_db` (whose
/// definitions the Forge table migrations use), computed by their build scripts. It changes
/// whenever this build could create different Forge tables: another Forge version, another set of
/// table features, or edits to either crate through a path dependency or `[patch]`. Other
/// dependencies are not hashed: a product testing against a patched dependency that changes the
/// generated DDL (`SeaQuery`, say) changes its own fingerprint. Products add it to the fingerprint of
/// their test schema templates next to a hash of their own migrations, so a template is never
/// reused for a different schema.
#[must_use]
pub fn forge_schema_fingerprint() -> String {
    format!(
        "forge-{}-{}",
        env!("ASTER_FORGE_DB_MIGRATION_SOURCE_FINGERPRINT"),
        aster_forge_db::SOURCE_FINGERPRINT
    )
}

pub use index::{drop_index_if_exists, rename_mysql_index_if_exists};
pub use schema::{
    big_integer_primary_key, json_text_column_for_final_schema,
    nullable_json_text_column_for_backfill, utc_date_time_column, utc_date_time_column_for_backend,
};
pub use search::{
    SqliteFtsConfig, ensure_postgres_extension, execute_sqlite_statements,
    mysql_fulltext_index_sql, postgres_drop_index, postgres_trigram_index,
    sqlite_fts_down_statements, sqlite_fts_up_statements, sqlite_fts_up_statements_with_rowid,
};

#[cfg(test)]
mod tests {
    #[test]
    fn the_forge_schema_fingerprint_names_both_crates() {
        let fingerprint = super::forge_schema_fingerprint();
        let parts: Vec<&str> = fingerprint.split('-').collect();
        assert_eq!(parts.len(), 3, "{fingerprint}");
        assert_eq!(parts[0], "forge");
        for hash in &parts[1..] {
            assert_eq!(hash.len(), 16, "{fingerprint}");
            assert!(
                hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "{fingerprint}"
            );
        }
        assert_eq!(
            fingerprint,
            super::forge_schema_fingerprint(),
            "deterministic"
        );
    }
}
