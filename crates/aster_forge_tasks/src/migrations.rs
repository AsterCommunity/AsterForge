//! The Forge migrations of the tasks domain (feature `migrations`): the frozen entries that
//! create `aster_forge_scheduled_tasks`, `aster_forge_tasks`, `aster_forge_task_lanes` and
//! `aster_forge_scheduled_task_events`, and the legacy-table imports.
//!
//! Products extend [`migrations()`] into their `ForgeMigrations` and start through
//! `run_product_migrations`, which records the entries as `com.astercosm.forge.tasks/<entry>` in
//! `aster_forge_migrations` and verifies the tables before it returns the `ForgeReady` the
//! [`crate::ScheduledTaskDbStore`] and the [`crate::TaskStore`] are connected from.
//!
//! Entries are history: each one is a frozen module (`m<date>_<seq>_<table>`, the sequence
//! counting from `000001` within the date). A schema change is an entity change plus a new
//! entry appended to the set, in the same change; a released entry never changes.

use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::ForgeMigrationSet;

pub mod legacy;
mod m20261204_000001_scheduled_tasks;
mod m20261212_000001_scheduled_task_events;
mod names;
pub(crate) mod queue;

/// The tasks domain's migration set: its entries in order, declaring the stores' tables, for
/// `ForgeMigrations::extend`.
///
/// ```ignore
/// let forge = ForgeMigrations::new().extend(aster_forge_tasks::migrations());
/// let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
/// let schedule_store = ScheduledTaskDbStore::connect(&ready, ())?;
/// let task_store = TaskStore::connect(&ready, instance)?;
/// ```
#[must_use]
pub fn migrations() -> ForgeMigrationSet {
    let mut tables = crate::ScheduledTaskDbStore::tables();
    tables.extend(crate::TaskStore::tables());
    ForgeMigrationSet::new(crate::DOMAIN, tables)
        .entry(m20261204_000001_scheduled_tasks::ENTRY)
        .entry(queue::m20261211_000001_tasks::ENTRY)
        .entry(queue::m20261211_000002_task_lanes::ENTRY)
        .entry(m20261212_000001_scheduled_task_events::ENTRY)
}

#[cfg(test)]
mod tests;
