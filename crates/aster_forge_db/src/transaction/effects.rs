//! Transaction boundary with side effects applied according to its outcome.

use super::{
    BoundaryKind, RootConnection, TransactionOutcome, TransactionSource, boundary_span,
    run_transaction,
};
use crate::DbError;
use aster_forge_logging::{FailureEdge, FailureRun, Instrument, Recovery};
use std::panic::Location;
use std::{future::Future, ops::AsyncFnOnce};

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
/// `finish` runs exactly once per [`with_transaction_effects`] call that runs to
/// completion. It cannot fail: report problems through logs or a persistent
/// retry record, because the transaction result has already been decided.
pub trait TransactionEffects {
    /// Applies the recorded effects for the transaction's `outcome`.
    fn finish(self, outcome: TransactionOutcome) -> impl Future<Output = ()> + Send;
}

/// Runs `operation` in one write transaction, as [`super::with_transaction`] does, and then
/// applies the side effects outside the database it recorded in `effects` through
/// [`TransactionEffects::finish`], exactly once, with the [`TransactionOutcome`]. Use it when
/// a transaction also invalidates caches or deletes objects: an unknown commit outcome still
/// runs the invalidation, and a rollback never deletes. It runs once on a connection only (never
/// nested); to run it again after a deadlock use [`super::with_transaction_effects_retrying`].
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
/// Dropping a running transaction before it ends skips `finish`: the commit outcome is
/// unknown and pending effects are lost. Dropping it during `finish` abandons the remaining
/// effects. Each phase has its own process-wide warning run, separate from the transaction
/// boundary: the first drop logs WARN, repeats log DEBUG. The next completed `finish` logs
/// one INFO per active run and resets both; a plain transaction cannot reset them. INFO
/// does not mean lost effects ran. Effects that must eventually complete need a persistent
/// retry or reconciliation path that does not depend on this future.
///
/// # Errors
///
/// Returns an error when transaction setup, execution, or finalization fails.
#[track_caller]
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the source, the effects, the callback, `T` and `E` are, which the caller chooses"
)]
pub fn with_transaction_effects<S, X, F, T, E>(
    db: &S,
    effects: X,
    operation: F,
) -> impl Future<Output = std::result::Result<T, E>>
where
    S: TransactionSource<Connection: RootConnection>,
    X: TransactionEffects,
    F: for<'txn> AsyncFnOnce(S::Handle<'txn>, &mut X) -> std::result::Result<T, E>,
    E: From<DbError>,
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

/// Failure runs of effects dropped without being applied, and while being applied. Both are
/// edge-triggered across the process: the first incident of a run logs WARN, repeats log DEBUG,
/// and the next effects boundary that completes ends the run (INFO).
pub(super) static DROPPED_EFFECTS_BEFORE_END: FailureEdge = FailureEdge::new();
pub(super) static DROPPED_EFFECTS_WHILE_APPLYING: FailureEdge = FailureEdge::new();

/// Logs when recorded effects are dropped without being applied.
pub(super) struct PendingEffects {
    outcome: Option<TransactionOutcome>,
    done: bool,
}

impl PendingEffects {
    /// No effects to lose, so nothing to log.
    pub(super) const fn none() -> Self {
        Self {
            outcome: None,
            done: true,
        }
    }

    pub(super) const fn new() -> Self {
        Self {
            outcome: None,
            done: false,
        }
    }

    pub(super) fn applying(&mut self, outcome: TransactionOutcome) {
        self.outcome = Some(outcome);
    }

    pub(super) fn done(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        if DROPPED_EFFECTS_BEFORE_END.recovered() == Recovery::RunEnded {
            aster_forge_logging::info!("transaction effects completed after a dropped transaction");
        }
        if DROPPED_EFFECTS_WHILE_APPLYING.recovered() == Recovery::RunEnded {
            aster_forge_logging::info!(
                "transaction effects finished applying after a dropped effects run"
            );
        }
    }
}

impl Drop for PendingEffects {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        match self.outcome {
            None => match DROPPED_EFFECTS_BEFORE_END.failed() {
                FailureRun::Started => aster_forge_logging::warn!(
                    outcome = "dropped_outcome_unknown",
                    "transaction effects dropped before the transaction ended; \
                     the commit outcome is unknown and the effects were not applied"
                ),
                FailureRun::Continued => aster_forge_logging::debug!(
                    outcome = "dropped_outcome_unknown",
                    "transaction effects dropped before the transaction ended; \
                     the commit outcome is unknown and the effects were not applied"
                ),
            },
            Some(outcome) => match DROPPED_EFFECTS_WHILE_APPLYING.failed() {
                FailureRun::Started => aster_forge_logging::warn!(
                    outcome = outcome.as_str(),
                    "transaction effects dropped while being applied; \
                     some effects may not have run"
                ),
                FailureRun::Continued => aster_forge_logging::debug!(
                    outcome = outcome.as_str(),
                    "transaction effects dropped while being applied; \
                     some effects may not have run"
                ),
            },
        }
    }
}
