//! External sign-in (#230, feature `external`) over `aster_forge_external_auth`'s provider
//! drivers: the sign-in kernel ([`sign_in`]: the login start, the callback, accounts a provider
//! creates, the mail step and the link page) and the tables it keeps ([`store`]: linked
//! identities, login and pending flows; domain `com.astercosm.forge.external_auth`), on the
//! account kernel's lock order.
//!
//! What only the kernel may do stays crate-private: a provider's first factor, an account created
//! or proven through a provider, the unlocked look-up by address.
//!
//! ```compile_fail,E0624
//! fn mint(account: &aster_forge_auth::accounts::Account) -> aster_forge_auth::sign_in::FirstFactor {
//!     aster_forge_auth::sign_in::FirstFactor::provider(account)
//! }
//! ```
//!
//! ```compile_fail,E0624
//! async fn look_up(
//!     accounts: &aster_forge_auth::accounts::AccountStore,
//!     db: &sea_orm::DatabaseConnection,
//!     email: &aster_forge_validation::email::NormalizedEmail,
//! ) {
//!     let _ = accounts.find_by_email_in(db, email).await;
//! }
//! ```
//!
//! ```compile_fail,E0603
//! use aster_forge_auth::flows::ProviderAccount;
//! ```

pub mod sign_in;
pub mod store;
#[cfg(all(test, feature = "migrations"))]
mod testing;
