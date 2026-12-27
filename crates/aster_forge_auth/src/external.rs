//! External sign-in (#230, feature `external`) over `aster_forge_external_auth`'s provider
//! drivers: the sign-in kernel ([`sign_in`]: the login start, the callback, accounts a provider
//! creates, the mail step and the link page) and the tables it keeps ([`store`]: linked
//! identities, login and pending flows; domain `com.astercosm.forge.external_auth`), on the
//! account kernel's lock order.
//!
//! What only the kernel may do stays crate-private: a provider's first factor, an account created
//! or proven through a provider, the mail step's and the link page's mail, the unlocked look-up by
//! address, the source proof of a callback that signs the account in. Each `compile_fail` below has a twin with the same imports and receiver calling a
//! public item, which compiles: the pair shows that only the private call fails (on stable,
//! rustdoc does not check the error code).
//!
//! ```compile_fail,E0624
//! use aster_forge_auth::accounts::Account;
//! use aster_forge_auth::sign_in::FirstFactor;
//!
//! fn mint(account: &Account) -> FirstFactor {
//!     FirstFactor::established(account)
//! }
//! ```
//!
//! ```
//! use aster_forge_auth::accounts::Account;
//! use aster_forge_auth::sign_in::FirstFactor;
//!
//! fn mint(account: &Account) -> FirstFactor {
//!     FirstFactor::passkey(account, todo!())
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
//! ```
//! async fn look_up(
//!     accounts: &aster_forge_auth::accounts::AccountStore,
//!     db: &sea_orm::DatabaseConnection,
//!     email: &aster_forge_validation::email::NormalizedEmail,
//! ) {
//!     let _ = (accounts.find_in(db, todo!()).await, email);
//! }
//! ```
//!
//! ```compile_fail,E0624
//! use aster_forge_auth::browser::{BrowserRequest, BrowserSessions, RequestSourceMode, SourceChecked};
//!
//! fn mint(_browser: &BrowserSessions, _request: &BrowserRequest<'_>) -> SourceChecked {
//!     SourceChecked::of_external_callback()
//! }
//! ```
//!
//! ```
//! use aster_forge_auth::browser::{BrowserRequest, BrowserSessions, RequestSourceMode, SourceChecked};
//!
//! fn mint(browser: &BrowserSessions, request: &BrowserRequest<'_>) -> SourceChecked {
//!     browser.check_source(request, RequestSourceMode::Required).expect("a trusted source")
//! }
//! ```
//!
//! ```compile_fail,E0603
//! use aster_forge_auth::flows::ProviderAccount;
//! ```
//!
//! ```
//! use aster_forge_auth::flows::AccountFlows;
//! ```
//!
//! ```compile_fail,E0624
//! use aster_forge_auth::flows::{AccountFlows, AccountHooks};
//!
//! fn call<H: AccountHooks>(flows: &AccountFlows<H>) {
//!     let _ = flows.create_from_provider_in(todo!(), todo!(), todo!());
//! }
//! ```
//!
//! ```
//! use aster_forge_auth::flows::{AccountFlows, AccountHooks};
//!
//! fn call<H: AccountHooks>(flows: &AccountFlows<H>) {
//!     let _ = flows.request_password_reset(todo!(), todo!(), todo!());
//! }
//! ```
//!
//! ```compile_fail,E0624
//! use aster_forge_auth::flows::{AccountFlows, AccountHooks};
//!
//! fn call<H: AccountHooks>(flows: &AccountFlows<H>) {
//!     let _ = flows.prove_through_provider_in(todo!(), todo!());
//! }
//! ```
//!
//! ```
//! use aster_forge_auth::flows::{AccountFlows, AccountHooks};
//!
//! fn call<H: AccountHooks>(flows: &AccountFlows<H>) {
//!     let _ = flows.request_password_reset(todo!(), todo!(), todo!());
//! }
//! ```
//!
//! ```compile_fail,E0624
//! use aster_forge_auth::flows::{AccountFlows, AccountHooks};
//!
//! fn call<H: AccountHooks>(flows: &AccountFlows<H>) {
//!     let _ = flows.mail_external_step_in(todo!(), todo!(), todo!(), todo!());
//! }
//! ```
//!
//! ```
//! use aster_forge_auth::flows::{AccountFlows, AccountHooks};
//!
//! fn call<H: AccountHooks>(flows: &AccountFlows<H>) {
//!     let _ = flows.request_password_reset(todo!(), todo!(), todo!());
//! }
//! ```
//!
//! ```compile_fail,E0624
//! use aster_forge_auth::flows::{AccountFlows, AccountHooks};
//!
//! fn call<H: AccountHooks>(flows: &AccountFlows<H>) {
//!     let _ = flows.identity_linked_in(todo!(), todo!(), todo!(), todo!(), todo!());
//! }
//! ```
//!
//! ```
//! use aster_forge_auth::flows::{AccountFlows, AccountHooks};
//!
//! fn call<H: AccountHooks>(flows: &AccountFlows<H>) {
//!     let _ = flows.request_password_reset(todo!(), todo!(), todo!());
//! }
//! ```

pub mod sign_in;
pub mod store;
mod upkeep;
