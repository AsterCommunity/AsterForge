//! Runtime leases: which service instance runs a process-level singleton group.
//!
//! The supervisor, its health handle and its crate-private store contract (`supervisor`), the database store over
//! `aster_forge_runtime_leases` (`store`, feature `store`) and that table's Forge migrations
//! (`migrations`, feature `migrations`).

#[cfg(feature = "migrations")]
pub(super) mod migrations;
#[cfg(feature = "store")]
pub(super) mod store;
pub(super) mod supervisor;
