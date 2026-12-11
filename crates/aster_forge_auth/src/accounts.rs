//! Accounts in a Forge-owned table (feature `accounts`): who may sign in, with which address and
//! password, and the first lock of every auth write.
//!
//! [`AccountStore`] owns `aster_forge_auth_accounts` (domain [`ACCOUNTS_DOMAIN`]), whose
//! migrations (`migrations()`) also create the session and pending sign-in tables that
//! [`crate::sessions`] and [`crate::sign_in`] write. Products keep everything else about a user
//! (role, quota, display name) in a profile table of their own whose key references the account's
//! `id`.
//!
//! - **Look up outside, lock first inside.** Find an account (`find_*_in`) before the transaction;
//!   inside it, the store's lock is the first statement, and the decision is made on the row it
//!   returns ([`Held::account`]). On `MySQL` an earlier plain read would fix the transaction's
//!   snapshot, and later plain reads would not see what committed while it waited for the lock.
//!   The sign-in locks ([`crate::sign_in`]) and the session locks ([`crate::sessions`]) are
//!   methods of [`AccountStore`] too, so every auth write starts here.
//! - **Accounts are marked deleted, never removed.** Ids, public ids and usernames are not reused.
//!   Every lookup and lock here sees live accounts only; [`AccountStore::any_ever_in`] tells
//!   whether any account ever existed, from a record of the first one rather than the rows. One
//!   exception (feature `flows`): an account a registration created that never activated within
//!   its registration window ([`Account::registration_expires_at`]) is removed for good
//!   (`AccountFlows::delete_unactivated`), and its username and address are free again; it never
//!   signed in, so its public id was never handed out. Imported accounts are never removed so.
//!
//! Every transaction that writes runs on `aster_forge_db`'s retrying boundaries over an
//! [`AuthConnection`](crate::AuthConnection).
//!
//! # Lists
//!
//! One side orders and pages; the other contributes a set of account ids:
//!
//! - **Forge orders** (a sort key of the account table): [`AccountStore::page_in`] with an
//!   [`AccountFilter`], and an [`AccountScope`] for the product's own conditions (a role, a team).
//! - **The product orders** (a column of its own, say storage used): its own query, with
//!   [`AccountFilter::restrict`] on its account column, then [`AccountStore::find_many_in`] for
//!   the account fields of the page.
//!
//! Every list sees live accounts only. A row holding a value the store never writes is set aside
//! and reported ([`UnreadableAccount`]), so the rest of the list still shows. Run a page, its count
//! ([`AccountStore::count_in`](crate::accounts::AccountStore::count_in), the one way to count) and
//! the product's own reads in one `aster_forge_db::transaction::with_read_snapshot`, so they agree.
//!
//! [`AccountStore::page_in`]: crate::accounts::AccountStore::page_in
//! [`AccountStore::find_many_in`]: crate::accounts::AccountStore::find_many_in

#[cfg(feature = "flows")]
mod admin;
#[cfg(feature = "flows")]
mod email;
pub(crate) mod entity;
mod error;
mod first_account;
mod held;
mod holds;
#[cfg(feature = "migrations")]
pub mod import;
mod invitations;
pub mod lifecycle;
mod list;
#[cfg(feature = "migrations")]
mod migrations;
mod model;
pub(crate) mod rows;
mod store;
#[cfg(feature = "test-support")]
pub mod test_support;
#[cfg(feature = "flows")]
mod unactivated;

#[cfg(feature = "flows")]
pub(crate) use admin::Renamed;
#[cfg(feature = "flows")]
pub(crate) use holds::upkeep::ExpiredHold;
#[cfg(feature = "flows")]
pub(crate) use lifecycle::AddressWrite;
#[cfg(all(feature = "mfa", feature = "migrations"))]
pub(crate) use rows::live_ids;

pub use error::AccountStoreError;
pub(crate) use error::Result;
#[cfg(feature = "flows")]
pub use held::DeletedAdminHeld;
pub use held::{
    AccountLock, AdminHeld, Created, DeletedHeld, DeletedLock, Held, HoldsAccount, NewlyCreated,
    TakenAddress,
};
#[cfg(feature = "flows")]
pub(crate) use invitations::LockedInvitation;
pub use invitations::{Invitation, InvitationCursor, InvitationId, InvitationPage};
pub use list::{
    AccountCursor, AccountFilter, AccountLabel, AccountOrder, AccountPage, AccountPageQuery,
    AccountScope, AccountSearch, AccountSortKey, AccountSortValue, AccountsRead, DeletedCursor,
    DeletedPage, PAGE_LIMIT_MAX, SEARCH_TERM_MAX_BYTES, StandingKind, UnreadableAccount,
};
#[cfg(feature = "migrations")]
pub use migrations::migrations;
#[cfg(any(feature = "flows", feature = "test-support"))]
pub(crate) use model::NewRow;
#[cfg(feature = "flows")]
pub(crate) use model::RowStanding;
pub use model::{Account, AccountStatus, DeletedAccount, EmailStanding, LoginAccount, NewAccount};
#[cfg(any(feature = "flows", feature = "test-support"))]
pub(crate) use store::CreatedRow;
pub use store::{ACCOUNTS_DOMAIN, AccountStore};
