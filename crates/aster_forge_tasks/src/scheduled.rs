//! Scheduled runtime tasks: product jobs with a stable name and interval, coordinated through the
//! `aster_forge_scheduled_tasks` catalog.
//!
//! The task's identity (`key`) and its product metadata (`metadata`), the dedupe key of one firing
//! (`dedupe`), the catalog contract and its runners (`schedule`, feature `runtime`) and the
//! table's store (`store`, feature `store`). Its Forge migrations are the domain's
//! (`crate::migrations`, feature `migrations`).

pub(super) mod dedupe;
pub(super) mod key;
pub(super) mod metadata;
#[cfg(feature = "runtime")]
pub(super) mod schedule;
pub(super) mod status;
#[cfg(feature = "store")]
pub(super) mod store;
