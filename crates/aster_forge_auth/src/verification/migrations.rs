//! The Forge migrations of the auth domain (features `verification` and `migrations`): the frozen
//! entries that create `aster_forge_auth_verification_tokens` and
//! `aster_forge_auth_verification_cooldowns`.
//!
//! Products that use verification tokens or cooldowns extend [`migrations()`] into their
//! `ForgeMigrations`; `run_product_migrations` records the entries as
//! `com.astercosm.forge.auth/<entry>` and verifies both tables before it returns the
//! `ForgeReady` the [`super::VerificationTokenStore`] and the [`super::CooldownStore`] are
//! connected from.
//!
//! Entries are history: each one is a frozen module (`m<date>_<seq>_<table>`, the sequence
//! counting from `000001` within the domain). A schema change is an entity change plus a new
//! entry appended to the set, in the same change; a released entry never changes.

use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::ForgeMigrationSet;

mod m20261203_000001_verification_tokens;
mod m20261203_000002_verification_cooldowns;
pub(crate) mod names;

/// The auth domain's migration set: its entries in order, declaring both stores' tables, for
/// `ForgeMigrations::extend`.
///
/// ```ignore
/// let forge = ForgeMigrations::new().extend(aster_forge_auth::verification::migrations());
/// let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
/// let tokens = VerificationTokenStore::connect_with(&ready, TokenKeys::derive(&master_key))?;
/// let cooldowns = CooldownStore::connect_with(&ready, CooldownKey::derive(&master_key))?;
/// ```
#[must_use]
pub fn migrations() -> ForgeMigrationSet {
    let mut tables = super::VerificationTokenStore::tables();
    tables.extend(super::CooldownStore::tables());
    ForgeMigrationSet::new(super::VERIFICATION_DOMAIN, tables)
        .entry(m20261203_000001_verification_tokens::ENTRY)
        .entry(m20261203_000002_verification_cooldowns::ENTRY)
}

#[cfg(test)]
mod tests;
