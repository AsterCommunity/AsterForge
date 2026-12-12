//! The durable task queue: product background tasks.
//!
//! The task lifecycle as an explicit state machine (`lifecycle`, #695) and the Forge-owned table
//! that persists it (`store`, feature `store`); the product's side (feature `store`): kinds
//! (`kind`), the queue handle (`handle`, `new_task`, `view`), handlers and their context
//! (`handler`, `context`) and the lane consumers that run them (`lane`, `metrics`); steps
//! (`steps`), the lease (`lease`), retry classes (`retry`), ensure (`ensure`), the queue's own
//! upkeep (`upkeep`), and the
//! independently running consumer runner (`consumer`, feature `runtime`).

#[cfg(feature = "runtime")]
pub(super) mod consumer;
#[cfg(feature = "store")]
pub(super) mod context;
pub(super) mod dispatch;
pub(super) mod ensure;
#[cfg(feature = "store")]
pub(super) mod handle;
#[cfg(feature = "store")]
pub(super) mod handler;
pub(super) mod kind;
#[cfg(feature = "store")]
pub(super) mod lane;
pub(super) mod lease;
pub(super) mod lifecycle;
pub(super) mod metrics;
#[cfg(feature = "store")]
pub(super) mod new_task;
pub(super) mod retry;
pub(super) mod steps;
#[cfg(feature = "store")]
pub(crate) mod store;
#[cfg(feature = "store")]
mod upkeep;
#[cfg(feature = "store")]
pub(super) mod view;
