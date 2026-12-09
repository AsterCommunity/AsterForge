//! The Forge migrations of the MFA domain (features `mfa` and `migrations`): the frozen entries
//! that create `aster_forge_auth_totp_factors` and `aster_forge_auth_recovery_codes`.
//!
//! Products that use MFA extend [`migrations()`] into their `ForgeMigrations`;
//! `run_product_migrations` records the entries as `com.astercosm.forge.auth.mfa/<entry>` and
//! verifies both tables before it returns the `ForgeReady` the [`super::MfaStore`] is connected
//! from. A product that does not use MFA extends nothing and gets no MFA table.
//!
//! Entries are history: each one is a frozen module (`m<date>_<seq>_<table>`, the sequence
//! counting from `000001` within the domain). A schema change is an entity change plus a new
//! entry appended to the set, in the same change; a released entry never changes.

use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::ForgeMigrationSet;

mod m20261203_000001_totp_factors;
mod m20261203_000002_recovery_codes;
pub(crate) mod names;

/// The MFA domain's migration set: its entries in order, declaring the store's tables, for
/// `ForgeMigrations::extend`.
///
/// ```ignore
/// let forge = ForgeMigrations::new().extend(aster_forge_auth::mfa::migrations());
/// let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
/// let mfa = MfaStore::connect_with(&ready, MfaSecretKeys::new(master_key))?;
/// ```
#[must_use]
pub fn migrations() -> ForgeMigrationSet {
    ForgeMigrationSet::new(super::MFA_DOMAIN, super::MfaStore::tables())
        .requires(crate::accounts::ACCOUNTS_DOMAIN)
        .entry(m20261203_000001_totp_factors::ENTRY)
        .entry(m20261203_000002_recovery_codes::ENTRY)
}

// The tables reference the account table, so the tests need it.
#[cfg(all(test, feature = "accounts"))]
mod tests;
