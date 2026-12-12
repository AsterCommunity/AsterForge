//! The task lifecycle as one explicit state machine (#695): a task's [`TaskState`] (every stored
//! dimension a transition reads), the [`TaskEvent`]s that change it, and the only transition
//! function, [`TaskState::next`]. It is pure: the store's executor locks the task's row, reads its
//! state and the clock, calls [`TaskState::next`], and writes the [`TaskTransition`] it returns;
//! nothing else writes a task's status, token or lease.
//!
//! | Event | From → to | Refused |
//! | --- | --- | --- |
//! | `Claim` | `Pending`/`Retry` due → `Processing`, token + 1; `Processing`/`Canceling` whose lease ended → same phase, token + 1 | `NotDue`, `Leased`, `Finished`, `TokenExhausted` |
//! | `Heartbeat` | `Processing` / `Canceling` → the same phase, lease renewed (a handler that has not stopped keeps its lease) | `Stale` / `Finished` |
//! | `Progress` | `Processing` → `Processing`, lease renewed | `CancellationRequested` while `Canceling`; else `Stale` / `Finished` |
//! | `Succeed` | `Processing` → `Succeeded` | as `Heartbeat` |
//! | `Fail` | `Processing` → `Retry` (automatic class, attempts + 1 below the budget), else `Failed` | as `Heartbeat` |
//! | `Release` | `Processing` → `Retry` due now, the attempt not counted | as `Heartbeat` |
//! | `AcknowledgeCancel` | `Canceling` → `Canceled` | `NotRequested` while `Processing`; else `Stale` / `Finished` |
//! | `FinishFailed` | `Processing` → `Retry`, `Canceling` → `Canceling` claimable after the delay; attempts + 1; set aside once they reach the budget | `Stale` / `Finished` |
//! | `RequestCancel` | `Processing` → `Canceling`; `Pending`/`Retry` → `Canceling` claimable now (a consumer finishes it) | `AlreadyRequested`, `Finished` |
//! | `ManualRetry` | `Failed` (manual) → `Pending`, attempts reset | `NotRetryable`, `NotFailed` |
//! | `Readmit` | a task set aside for its finish: `Retry` → `Retry` due now, `Canceling` → `Canceling` claimable now; attempts reset, mark lifted | `NotFailed` |
//! | `Purge` | finished before the boundary → deleted | `Retained` |
//!
//! Products read it too: whether an action is possible for a task they show is
//! `state.next(&event, now)`. A preview decides nothing; only the executor, under the row lock,
//! does.

mod effect;
mod event;
mod next;
mod state;

pub use effect::{
    TaskEffects, TaskLeaseEffect, TaskNotify, TaskOutcome, TaskQuarantine, TaskRefusal,
    TaskTransition,
};
pub use event::TaskEvent;
pub use state::{ProcessingToken, TaskFailureRetry, TaskPhase, TaskState};

#[cfg(test)]
mod tests;
