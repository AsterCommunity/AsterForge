//! Every statement on `aster_forge_auth_invitations` (#683): the invitations an administrator
//! issued, their end, and an administrator's list. The account flows decide every write through
//! the invitation lifecycle ([`lifecycle::invitation`](super::lifecycle::invitation)); the
//! statements here write only what it decided.
//!
//! Each invitation is a row; its link is a verification token of the account flows (subject
//! `com.astercosm.forge.auth.invitation#<id>`), mailed only to the invited address. An invitation's row keeps its address
//! while it is pending, expired or revoked; once accepted it keeps the account it created
//! instead, and no address: the account has the address, and a later deletion of the account
//! leaves none behind here.
//!
//! Locks: an invitation's row is locked at the token stage of the lock order (account → flow →
//! mfa → cooldown → token → identity), before its link's token row: the issue after the
//! address's allowance (whose slots serialize two issues to one address), the revocation first,
//! and the acceptance after the account it creates.

//!
//! The table and its migration belong to the accounts domain with or without feature
//! `invitations` (one schema per domain); the store's statements ([`store`]) only with it.

use aster_forge_db::schema::TableSpec;

mod entity;
/// The schema test's view of the table (`rows/tests.rs`).
#[cfg(all(test, feature = "migrations"))]
pub(super) mod tests;

use entity::Entity;

#[cfg(feature = "invitations")]
mod store;
#[cfg(feature = "invitations")]
pub(crate) use store::LockedInvitation;
#[cfg(feature = "invitations")]
pub use store::{Invitation, InvitationId};

/// The invitation table, for the accounts domain's verified set.
pub(super) fn tables() -> Vec<TableSpec> {
    vec![TableSpec::of::<Entity>()]
}
