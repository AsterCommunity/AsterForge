//! The Forge migrations of the accounts domain (features `accounts` and `migrations`): the frozen
//! entries that create `aster_forge_auth_accounts` and `aster_forge_auth_username_holds`.
//!
//! Entries are history: each one is a frozen module (`m<date>_<seq>_<table>`). A schema change is
//! an entity change plus a new entry; a released entry never changes.

use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db_migration::ForgeMigrationSet;

pub(super) mod m20261208_000001_accounts;
pub(super) mod m20261209_000003_username_holds;
pub(super) mod names;

/// The accounts domain's migration set, for `ForgeMigrations::extend`.
///
/// ```ignore
/// let forge = ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations());
/// let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
/// let accounts = AccountStore::connect_with(&ready, RegistrationWindow::secs::<86400>())?;
/// ```
#[must_use]
pub fn migrations() -> ForgeMigrationSet {
    ForgeMigrationSet::new(crate::ACCOUNTS_DOMAIN, super::AccountStore::tables())
        .entry(m20261208_000001_accounts::ENTRY)
        .entry(m20261209_000003_username_holds::ENTRY)
}
