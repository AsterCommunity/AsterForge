//! The Forge migrations of the accounts domain (features `accounts` and `migrations`): the frozen
//! entries that create `aster_forge_auth_accounts`, `aster_forge_auth_sessions`,
//! `aster_forge_auth_pending_sign_ins`, `aster_forge_auth_username_holds` and
//! `aster_forge_auth_first_account`.
//!
//! Entries are history: each one is a frozen module (`m<date>_<seq>_<table>`). A schema change is
//! an entity change plus a new entry; a released entry never changes.

use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db_migration::ForgeMigrationSet;

pub(super) mod m20261208_000001_accounts;
pub(super) mod m20261209_000001_sessions;
pub(super) mod m20261209_000002_pending_sign_ins;
pub(super) mod m20261209_000003_username_holds;
pub(super) mod m20261210_000001_registration_expiry;
pub(super) mod m20261210_000002_first_account;
pub(super) mod m20261211_000001_access_review;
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
    ForgeMigrationSet::new(
        crate::accounts::ACCOUNTS_DOMAIN,
        super::AccountStore::tables(),
    )
    .entry(m20261208_000001_accounts::ENTRY)
    .entry(m20261209_000001_sessions::ENTRY)
    .entry(m20261209_000002_pending_sign_ins::ENTRY)
    .entry(m20261209_000003_username_holds::ENTRY)
    .entry(m20261210_000001_registration_expiry::ENTRY)
    .entry(m20261210_000002_first_account::ENTRY)
    .entry(m20261211_000001_access_review::ENTRY)
}
