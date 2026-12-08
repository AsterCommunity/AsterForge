//! Transaction boundary with side effects applied according to its outcome.

use super::{
    BoundaryKind, RootConnection, TransactionOutcome, TransactionSource, boundary_span,
    retry_decision, run_transaction,
};
use crate::DbError;
use aster_forge_logging::Instrument;
use std::panic::Location;
use std::{
    future::Future,
    ops::{AsyncFnMut, AsyncFnOnce},
};

/// Side effects recorded while a transaction runs and applied once it ends.
///
/// Implementations live in the product: they hold whatever handles they need
/// (cache, object storage) and decide per effect how to react to the
/// [`TransactionOutcome`]. The rule products should follow:
///
/// - idempotent follow-ups (cache invalidation, reload signals) run when
///   [`TransactionOutcome::may_have_committed`] holds. This narrows the
///   stale-read window but cannot guarantee freshness: a commit that becomes
///   visible only after the invalidation can leave an old value that another
///   reader refilled in the cache until it expires or is invalidated again;
/// - irreversible follow-ups (deleting external objects) run only when
///   [`TransactionOutcome::is_committed`] holds; otherwise they are left to a
///   persistent cleanup path.
///
/// `finish` runs exactly once per [`with_effects`] call that runs to
/// completion. It cannot fail: report problems through logs or a persistent
/// retry record, because the transaction result has already been decided.
pub trait TransactionEffects {
    /// Applies the recorded effects for the transaction's `outcome`.
    fn finish(self, outcome: TransactionOutcome) -> impl Future<Output = ()> + Send;
}

/// Runs a transaction whose callback records side effects in `effects`, then
/// applies them through [`TransactionEffects::finish`] with the outcome.
///
/// The collector lives outside the transaction closure, so effects recorded
/// before a failing statement or a failed commit are still applied for the
/// outcome that actually happened. Code that takes part in a larger operation
/// should accept `(&txn, &mut effects)` and compose into the caller's
/// transaction instead of opening its own.
///
/// `db` decides what the callback receives besides `&mut effects` ([`TransactionSource`]): a
/// connection gives `&DatabaseTransaction`, `aster_forge_auth::AuthConnection` the auth witness.
///
/// Errors follow [`super::with_transaction`]: callback errors return unchanged,
/// boundary errors convert through `E: From<DbError>`, and a commit that may
/// have succeeded returns [`DbError::CommitOutcomeUnknown`] after `finish` ran
/// with [`TransactionOutcome::CommitOutcomeUnknown`]. The transaction is never
/// retried.
///
/// If the returned future is dropped before the transaction ends (task
/// cancellation), `finish` does not run and a warning is logged: the commit
/// outcome is unknown and the pending effects are lost. If it is dropped while
/// `finish` runs (for example a request timeout during object cleanup after a
/// confirmed commit), the remaining effects are abandoned with a warning and
/// never resumed. Effects that must eventually complete need a persistent
/// retry or reconciliation path that does not depend on this future.
///
/// # Errors
///
/// Returns an error when transaction setup, execution, or finalization fails.
#[track_caller]
pub fn with_effects<S, X, F, T, E>(
    db: &S,
    effects: X,
    operation: F,
) -> impl Future<Output = std::result::Result<T, E>>
where
    S: TransactionSource<Connection: RootConnection>,
    X: TransactionEffects,
    F: for<'txn> AsyncFnOnce(S::Handle<'txn>, &mut X) -> std::result::Result<T, E>,
    E: From<DbError> + std::fmt::Display,
{
    let span = boundary_span(BoundaryKind::Transaction, Location::caller());
    async move {
        let mut effects = effects;
        let mut pending = PendingEffects::new();
        let (result, outcome) = run_transaction(db, 1, async |txn: S::Handle<'_>| {
            operation(txn, &mut effects).await
        })
        .await;
        pending.applying(outcome);
        effects.finish(outcome).await;
        pending.done();
        result
    }
    .instrument(span)
}

/// [`with_effects`] with the bounded retries of [`super::with_transaction_retry`].
///
/// Every attempt gets a fresh collector from `make_effects` and its own
/// `finish` with that attempt's outcome, so effects recorded by an attempt
/// that rolled back are applied as [`TransactionOutcome::RolledBack`] and
/// never mixed into the attempt that commits. An attempt is retried only when
/// it is known to have rolled back and `should_retry` accepts its error; an
/// unknown commit outcome is never replayed.
///
/// The returned future is not `Send` when `operation` borrows captured state (#483), so such a
/// call does not compile in `tokio::spawn` or an axum handler.
///
/// # Errors
///
/// Returns the last attempt's error when it is not retried.
#[track_caller]
pub fn with_effects_retry<S, X, M, F, T, E, P>(
    db: &S,
    config: &crate::retry::RetryConfig,
    mut make_effects: M,
    mut operation: F,
    should_retry: P,
) -> impl Future<Output = std::result::Result<T, E>>
where
    S: TransactionSource<Connection: RootConnection>,
    X: TransactionEffects,
    M: FnMut() -> X,
    F: for<'txn> AsyncFnMut(S::Handle<'txn>, &mut X) -> std::result::Result<T, E>,
    E: From<DbError> + std::fmt::Display,
    P: Fn(&E) -> bool,
{
    let span = boundary_span(BoundaryKind::Retry, Location::caller());
    async move {
        let mut attempt = 1;
        loop {
            let mut effects = make_effects();
            let mut pending = PendingEffects::new();
            let (result, outcome) = run_transaction(db, attempt, async |txn: S::Handle<'_>| {
                operation(txn, &mut effects).await
            })
            .await;
            pending.applying(outcome);
            effects.finish(outcome).await;
            pending.done();
            match result {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let Some(delay) =
                        retry_decision(config, attempt, outcome, || should_retry(&error))
                    else {
                        return Err(error);
                    };
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }
    .instrument(span)
}

/// Logs when recorded effects are dropped without being applied.
struct PendingEffects {
    outcome: Option<TransactionOutcome>,
    done: bool,
}

impl PendingEffects {
    const fn new() -> Self {
        Self {
            outcome: None,
            done: false,
        }
    }

    fn applying(&mut self, outcome: TransactionOutcome) {
        self.outcome = Some(outcome);
    }

    fn done(&mut self) {
        self.done = true;
    }
}

impl Drop for PendingEffects {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        match self.outcome {
            None => aster_forge_logging::warn!(
                outcome = "dropped_outcome_unknown",
                "transaction effects dropped before the transaction ended; \
                 the commit outcome is unknown and the effects were not applied"
            ),
            Some(outcome) => aster_forge_logging::warn!(
                outcome = outcome.as_str(),
                "transaction effects dropped while being applied; \
                 some effects may not have run"
            ),
        }
    }
}
