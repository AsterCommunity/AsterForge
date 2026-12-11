//! The invitation table as the migrated schema has it, for the accounts domain's schema test.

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
