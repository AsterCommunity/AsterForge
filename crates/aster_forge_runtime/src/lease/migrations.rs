//! The Forge migrations of the runtime domain (feature `migrations`): the frozen entries that
//! create `aster_forge_runtime_leases`, and the legacy-table import.
//!
//! Products extend [`migrations()`] into their `ForgeMigrations` and start through
//! `run_product_migrations`, which records the entries as `com.astercosm.forge.runtime/<entry>` in
//! `aster_forge_migrations` and verifies the table before it returns the `ForgeReady` the
//! [`crate::RuntimeLeaseDbStore`] is connected from.
//!
//! Entries are history: each one is a frozen module (`m<date>_<seq>_<table>`, the sequence
//! counting from `000001` within the domain). A schema change is an entity change plus a new
//! entry appended to the set, in the same change; a released entry never changes.

use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::ForgeMigrationSet;

pub mod legacy;
mod m20261204_000001_runtime_leases;
mod names;

/// The runtime domain's migration set: its entries in order, declaring the store's tables, for
/// `ForgeMigrations::extend`.
///
/// ```ignore
/// let forge = ForgeMigrations::new().extend(aster_forge_runtime::migrations());
/// let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
/// let lease_store = RuntimeLeaseDbStore::connect(&ready, ())?;
/// ```
#[must_use]
pub fn migrations() -> ForgeMigrationSet {
    ForgeMigrationSet::new(crate::DOMAIN, crate::RuntimeLeaseDbStore::tables())
        .entry(m20261204_000001_runtime_leases::ENTRY)
}

#[cfg(test)]
mod tests;
