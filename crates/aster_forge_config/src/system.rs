//! The runtime system configuration, stored in the database: setting definitions and their
//! registry, value conversion, the record and its presentation, in-process runtime snapshots,
//! the `aster_forge_system_config` table (feature `store`) and its Forge migrations (feature
//! `migrations`), and cross-process reload notifications. Its items are reached from the crate
//! root.

#[cfg(feature = "migrations")]
pub(crate) mod migrations;
pub(crate) mod notification;
pub(crate) mod record;
pub(crate) mod registry;
pub(crate) mod runtime;
pub(crate) mod setting;
#[cfg(feature = "store")]
pub(crate) mod store;
pub(crate) mod value;
