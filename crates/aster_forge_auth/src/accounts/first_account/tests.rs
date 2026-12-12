use super::entity::Entity;

/// The table as the migrated schema has it, for the accounts domain's schema test.
pub(in crate::accounts) fn entity_table() -> aster_forge_db_migration::testing::EntityTable {
    aster_forge_db_migration::testing::EntityTable::of::<Entity>()
}
