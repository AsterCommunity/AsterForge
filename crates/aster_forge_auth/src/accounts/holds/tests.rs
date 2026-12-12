use super::entity::Entity;
use crate::accounts::migrations::names;

/// The hold table as the migrated schema has it, for the accounts domain's schema test.
pub(in crate::accounts) fn entity_table() -> aster_forge_db_migration::testing::EntityTable {
    aster_forge_db_migration::testing::EntityTable::of::<Entity>()
        .index(names::HELD_UNTIL_INDEX, &[names::HELD_UNTIL])
        .binary_key(names::HOLD_USERNAME)
}
