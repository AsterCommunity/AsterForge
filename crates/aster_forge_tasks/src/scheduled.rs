//! Scheduled runtime tasks: product jobs with a stable name and interval, coordinated through the
//! `aster_forge_scheduled_tasks` catalog.
//!
//! The task's identity (`key`) and its product metadata (`metadata`), the dedupe key of one firing
//! (`dedupe`), the catalog contract and its runners (`schedule`, feature `runtime`), the table's
//! store (`store`, feature `store`) and its Forge migrations (`migrations`, feature `migrations`).

pub(super) mod dedupe;
pub(super) mod key;
pub(super) mod metadata;
#[cfg(feature = "migrations")]
pub(super) mod migrations;
#[cfg(feature = "runtime")]
pub(super) mod schedule;
#[cfg(feature = "store")]
pub(super) mod store;
