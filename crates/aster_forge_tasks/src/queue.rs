//! The durable task queue: product background tasks persisted in the product's own table.
//!
//! The task lifecycle as an explicit state machine (`lifecycle`, #695). Typed specs and their
//! payload codec (`spec`, `registry`), steps (`steps`), the processing lease and its heartbeat
//! (`lease`, `heartbeat`), lane claims and dispatch (`dispatch`), the claimed task's execution
//! and retry (`execution`, `retry`), request-triggered enqueueing (`ensure`) and the
//! independently running consumer (`consumer`, feature `runtime`).

#[cfg(feature = "runtime")]
pub(super) mod consumer;
pub(super) mod dispatch;
pub(super) mod ensure;
pub(super) mod execution;
pub(super) mod heartbeat;
pub(super) mod lease;
pub(super) mod lifecycle;
pub(super) mod registry;
pub(super) mod retry;
pub(super) mod spec;
pub(super) mod steps;
