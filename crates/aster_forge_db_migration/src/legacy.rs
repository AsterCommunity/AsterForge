//! The mechanics that move products off the legacy (pre-`aster_forge_`) Forge tables.
//!
//! Before Forge owned its tables in its own migration sets ([`crate::ForgeMigrations`]), products
//! created them under unprefixed names (`runtime_leases`, `scheduled_tasks`, `mail_outbox`,
//! `audit_logs`, `system_config`) in their own migrations, with builders Forge exported. Each
//! domain crate keeps its table's frozen builders and its import (`aster_forge_audit::legacy`,
//! `aster_forge_config::system::legacy`, …); this module holds the import mechanics they share
//! ([`LegacyImport`]).
//!
//! **Adoption.** A product adopts the `aster_forge_*` tables with one ordinary product migration
//! per legacy table, appended to its own list (it runs after the Forge migrations, which
//! [`crate::run_product_migrations`] always runs first): [`LegacyImport::run`] copies the rows
//! into the Forge table and drops the legacy table; [`LegacyImport::discard`] drops a table of
//! short-lived state without importing it. On a fresh install the legacy migrations create empty
//! tables, the import moves nothing and drops them. The adoption release needs a hard cutover:
//! old instances (which use the legacy tables) must be stopped before the new one migrates.
//!
//! TODO(1.0): this module keeps the import from the legacy (pre-`aster_forge_`) tables that
//! products' shipped migrations still create; remove when every product has squashed its
//! migration history into a baseline (`AsterDrive` at 0.9.0 or 1.0.0, `AsterYggdrasil` at
//! 0.1.0), so no shipped migration refers to the legacy shapes and nothing needs importing
//! (#399).

mod import;
mod name;

pub use import::{
    ByteLimit, DerivedColumn, DerivedValue, LegacyImport, LegacyImportError, LegacyImportOutcome,
    OversizedValue, ParentKey, insert_keeping_ids,
};
