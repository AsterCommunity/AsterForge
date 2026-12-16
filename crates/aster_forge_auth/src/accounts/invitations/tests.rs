//! The invitation table as the migrated schema has it, for the accounts domain's schema test,
//! and (feature `invitations`) the pin of the store's lock-taking clock.

use super::entity::Entity;
use crate::accounts::migrations::names;

/// The entity table with its indexes and byte-exact columns.
pub(in crate::accounts) fn entity_table() -> aster_forge_db_migration::testing::EntityTable {
    aster_forge_db_migration::testing::EntityTable::of::<Entity>()
        .index(
            names::INVITATIONS_EMAIL_INDEX,
            &[names::INVITATION_EMAIL, names::INVITATION_STATUS],
        )
        .index(
            names::INVITATIONS_ISSUED_INDEX,
            &[names::INVITATION_ISSUED_AT, names::INVITATION_ID],
        )
        .binary_key(names::INVITATION_EMAIL)
        .binary_key(names::INVITATION_STATUS)
}

/// Pins the clock of the store's lock-taking work to [`TxnClock`](aster_forge_db::clock::TxnClock)
/// (#852): the call fails to compile if its function goes back to `&Clock` or `&self`, where
/// `now_unlocked` compiles.
#[cfg(feature = "invitations")]
#[expect(dead_code, reason = "a compile-time pin; it never runs")]
fn lock_taking_work_reads_a_txn_clock<'a>(
    txn: &'a sea_orm::DatabaseTransaction,
    clock: &'a aster_forge_db::clock::TxnClock,
) -> impl Sized + 'a {
    crate::accounts::AccountStore::lock_invitation_row(txn, clock, super::InvitationId::new(0))
}
