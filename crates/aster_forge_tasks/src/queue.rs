//! The durable task queue: product background tasks.
//!
//! The task lifecycle as an explicit state machine (`lifecycle`, #695) and the Forge-owned table
//! that persists it (`store`, feature `store`). Typed specs and their
//! payload codec (`spec`, `registry`), steps (`steps`), the processing lease and its heartbeat
//! (`lease`, `heartbeat`), lane claims and dispatch (`dispatch`), the claimed task's execution
//! and retry (`execution`, `retry`), request-triggered enqueueing (`ensure`) and the
//! independently running consumer (`consumer`, feature `runtime`).

#[cfg(feature = "runtime")]
pub(super) mod consumer;
pub(super) mod dispatch;
pub(super) mod ensure;
pub(super) mod execution;
#[cfg(feature = "store")]
pub(super) mod handle;
pub(super) mod heartbeat;
pub(super) mod kind;
pub(super) mod lease;
pub(super) mod lifecycle;
#[cfg(feature = "store")]
pub(super) mod new_task;
pub(super) mod registry;
pub(super) mod retry;
pub(super) mod spec;
pub(super) mod steps;
#[cfg(feature = "store")]
pub(crate) mod store;
#[cfg(feature = "store")]
pub(super) mod view;
