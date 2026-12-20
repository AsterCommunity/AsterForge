//! Coordinates startup cancellation against service takeover (#912).
//!
//! A termination signal during startup interrupts startup and must not run the product
//! stop hook; a signal after the runtime took the service over must run it. A signal that
//! races the handover — startup completed but the runtime has not taken the service over
//! yet — is decided by the runtime: the signal handler waits for the decision before it
//! runs or skips the hook, so neither outcome is lost.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

/// Startup is still running; no decision has been made.
const UNDECIDED: u8 = 0;
/// The runtime took the service over: a signal must run the product stop hook.
const TAKEN_OVER: u8 = 1;
/// Startup was cancelled or aborted: there is no service, the hook must be skipped.
const NO_SERVICE: u8 = 2;
/// The polled `run` future was dropped mid-startup: nobody will decide, skip the hook.
const ABANDONED: u8 = 3;

/// Neither the signal handler nor the runtime has claimed the handler task yet.
const HANDOVER_OPEN: u8 = 0;
/// The runtime decided to abort the idle handler because no signal arrived.
const HANDOVER_ABORTED: u8 = 1;
/// The signal handler woke for a termination trigger; the runtime must not abort it.
const HANDOVER_SIGNALED: u8 = 2;

/// The handover gate shared by the runtime and the termination-signal handler.
///
/// Every `run` path decides the gate right after the startup report is in: taken over on
/// success, no service on cancellation, abort, or install failure. The signal handler
/// cancels the shutdown token first and then calls [`TakeoverGate::decide`]; when the
/// state is still undecided, it waits for the runtime's decision instead of guessing.
///
/// The `handover` word is a separate atomic decision so the runtime's "abort the idle
/// handler" and the handler's "a signal arrived" cannot both win: the loser sees the
/// other's claim instead of racing between a check and an abort.
pub(crate) struct TakeoverGate {
    state: AtomicU8,
    handover: AtomicU8,
    notify: tokio::sync::Notify,
}

impl TakeoverGate {
    pub(crate) fn new() -> Self {
        Self {
            state: AtomicU8::new(UNDECIDED),
            handover: AtomicU8::new(HANDOVER_OPEN),
            notify: tokio::sync::Notify::new(),
        }
    }

    /// The signal handler woke for a termination trigger. Returns `true` when the handler
    /// owns the decision and stop hook; `false` when the runtime already decided to abort
    /// the idle handler, so the handler must not start a stop hook it cannot finish.
    pub(crate) fn note_signal(&self) -> bool {
        self.handover
            .compare_exchange(
                HANDOVER_OPEN,
                HANDOVER_SIGNALED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// The service ended without a signal; returns `true` when the runtime may abort the
    /// idle handler. `false` means a signal already claimed it: the runtime must join the
    /// handler and let its decision and stop hook finish.
    pub(crate) fn claim_abort(&self) -> bool {
        self.handover
            .compare_exchange(
                HANDOVER_OPEN,
                HANDOVER_ABORTED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// The startup report was a success and the runtime is about to await the service: a
    /// signal from now on runs the product stop hook.
    pub(crate) fn mark_taken_over(&self) {
        self.state.store(TAKEN_OVER, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Startup was cancelled or aborted: there is no service for the hook to stop.
    pub(crate) fn mark_no_service(&self) {
        self.state.store(NO_SERVICE, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Marks an undecided gate abandoned. Called when the polled `run` future is dropped
    /// mid-startup, because a dropped future never reaches a decision.
    fn abandon_if_undecided(&self) {
        if self
            .state
            .compare_exchange(UNDECIDED, ABANDONED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.notify.notify_waiters();
        }
    }

    /// Returns whether a just-arrived termination signal must run the product stop hook.
    ///
    /// Waits for the runtime's decision when the signal races the takeover. That wait
    /// always ends: the runtime decides the gate after every startup report without
    /// awaiting anything that the cancelled token keeps blocked, because the startup
    /// checkpoints observe the same token this handler just cancelled.
    pub(crate) async fn decide(&self) -> bool {
        loop {
            match self.state.load(Ordering::SeqCst) {
                TAKEN_OVER => return true,
                NO_SERVICE | ABANDONED => return false,
                _ => {}
            }
            // Register for the notification before re-checking the state, so a decision
            // made between the two loads cannot be missed.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.load(Ordering::SeqCst) != UNDECIDED {
                continue;
            }
            notified.await;
        }
    }
}

/// Keeps the gate decided when a polled `run` future is dropped mid-startup.
///
/// `AsterRuntime::run` holds one for the duration of the run. Every completed path leaves
/// the gate decided, so dropping the guard afterwards is a no-op; only a dropped run
/// future — which never reaches a decision — turns the gate abandoned here.
pub(crate) struct TakeoverGuard {
    gate: Arc<TakeoverGate>,
}

impl TakeoverGuard {
    pub(crate) fn new(gate: Arc<TakeoverGate>) -> Self {
        Self { gate }
    }
}

impl Drop for TakeoverGuard {
    fn drop(&mut self) {
        self.gate.abandon_if_undecided();
    }
}

#[cfg(test)]
mod tests;
