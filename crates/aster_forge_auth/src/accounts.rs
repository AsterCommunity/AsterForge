//! Accounts in a Forge-owned table (feature `accounts`): who may sign in, with which address and
//! password, and the first lock of every auth write.
//!
//! [`AccountStore`] owns `aster_forge_auth_accounts` (domain [`ACCOUNTS_DOMAIN`](crate::ACCOUNTS_DOMAIN)). Products keep
//! everything else about a user (role, quota, display name) in a profile table of their own whose
//! key references the account's `id`.
//!
//! - **Look up outside, lock first inside.** Find an account (`find_*_in`) before the transaction;
//!   inside it, the store's lock is the first statement, and the decision is made on the row it
//!   returns ([`Held::account`]). On `MySQL` an earlier plain read would fix the transaction's
//!   snapshot, and later plain reads would not see what committed while it waited for the lock.
//! - **A first factor is not a session.** [`FirstFactor`] (password, passkey) is for issuing a
//!   session only; everything a signed-in user does takes a [`SessionProof`], which a refresh token
//!   or a restricted session never gives.
//! - **Accounts are marked deleted, never removed.** Ids, public ids and usernames are not reused.
//!   Every lookup and lock here sees live accounts only; [`AccountStore::any_ever_in`] is the one
//!   read that counts the others.
//!
//! Every transaction that writes runs on `aster_forge_db`'s retrying boundaries over an
//! [`AuthConnection`](crate::AuthConnection). Issuing a session:
//!
//! ```ignore
//! let SignInLock::Held(held) = accounts.lock_first_factor(txn, &first_factor).await? else {
//!     return Ok(SignIn::Refused);
//! };
//! insert_session(&held.auth().transaction(), held.account().id(), ..).await?;
//! ```
//!
//! Anything that gives access (a passkey, an app password, a share) is inserted under the
//! account's lock as well, or an insert authorised before a password reset lands after it:
//!
//! ```ignore
//! let SessionLock::Held(held) = accounts.lock_session(txn, &session, Recency::Recent).await? else {
//!     return Ok(AddPasskey::SignInAgain);
//! };
//! insert_passkey(&held.auth().transaction(), held.account().id(), ..).await?;
//! ```

mod error;
mod held;
#[cfg(feature = "migrations")]
pub mod import;
mod list;
#[cfg(feature = "migrations")]
mod migrations;
mod model;
mod proof;
mod rows;
mod store;

pub use error::AccountStoreError;
pub use held::{
    AccountLock, Actor, AdminHeld, AdminLock, Created, DeletedHeld, DeletedLock, Held,
    HoldsAccount, SessionLock, SignInLock,
};
pub use list::{
    AccountCursor, AccountFilter, AccountLabel, AccountOrder, AccountPage, AccountPageQuery,
    AccountScope, AccountSearch, AccountSortKey, AccountSortValue, AccountsRead, DeletedCursor,
    DeletedPage, PAGE_LIMIT_MAX, SEARCH_TERM_MAX_BYTES, StandingKind, UnreadableAccount,
};
#[cfg(feature = "migrations")]
pub use migrations::migrations;
pub use model::{
    Account, AccountStatus, DeletedAccount, EmailStanding, LoginAccount, NewAccount, NewStanding,
};
pub use proof::{
    AccessReviewProof, FirstFactor, PasswordChangeProof, RECENT_SIGN_IN, Recency, SessionKind,
    SessionProof, SessionProofError,
};
pub use store::AccountStore;
