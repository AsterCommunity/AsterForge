//! The Forge migrations of the external auth domain (feature `migrations`): the frozen entries
//! that create the identity, login flow and pending flow tables, and the legacy-table imports.
//!
//! Products extend [`migrations()`] into their `ForgeMigrations` and start through
//! `run_product_migrations`, which records the entries as
//! `com.astercosm.forge.external_auth/<entry>` in `aster_forge_migrations` and verifies the tables
//! before it returns the `ForgeReady` the [`crate::external::store::ExternalIdentityStore`] is connected from.
//!
//! Entries are history: each one is a frozen module (`m<date>_<seq>_<table>`, the sequence
//! counting from `000001` within the domain). A schema change is an entity change plus a new
//! entry appended to the set, in the same change; a released entry never changes.

use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::ForgeMigrationSet;

pub mod legacy;
mod m20261203_000001_external_auth_identities;
mod m20261203_000002_external_auth_login_flows;
mod m20261203_000003_external_auth_pending_flows;
pub(crate) mod names;

/// The external auth domain's migration set: its entries in order, declaring the identity, login
/// flow and pending flow tables, for `ForgeMigrations::extend`.
///
/// ```ignore
/// let forge = ForgeMigrations::new().extend(aster_forge_auth::external::store::migrations());
/// let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
/// let identities = ExternalIdentityStore::connect(&ready, ())?;
/// ```
#[must_use]
pub fn migrations() -> ForgeMigrationSet {
    let mut tables = crate::external::store::ExternalIdentityStore::tables();
    tables.extend(crate::external::store::ExternalAuthFlowStore::tables());
    ForgeMigrationSet::new(crate::external::store::DOMAIN, tables)
        .requires(crate::accounts::ACCOUNTS_DOMAIN)
        .entry(m20261203_000001_external_auth_identities::ENTRY)
        .entry(m20261203_000002_external_auth_login_flows::ENTRY)
        .entry(m20261203_000003_external_auth_pending_flows::ENTRY)
}

#[cfg(test)]
mod tests;
