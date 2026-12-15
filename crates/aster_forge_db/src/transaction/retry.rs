//! The runners that repeat a transaction: [`with_transaction_retrying`] and
//! [`with_transaction_effects_retrying`].

use super::deadline::{self, CANCEL_GRACE, Cut};
use super::sealed::Sealed as _;
use super::{
    BoundaryKind, OpenBoundary, RootConnection, TransactionEffects, TransactionOutcome,
    TransactionSource, boundary_span, effects::PendingEffects, retry_decision,
};
use crate::retry::RetryConfig;
use crate::{DbError, DeadlineCut};
use aster_forge_logging::Instrument;
use std::future::Future;
use std::marker::PhantomData;
use std::panic::Location;
use std::pin::Pin;

/// What a retry callback receives for one attempt. Take it apart in the parameter list:
///
/// ```ignore
/// let (store, request) = (&store, &request);
/// with_transaction_effects_retrying(
///     &db,
///     &RetryConfig::deadlock(),
///     || CommitEffects::new(state),
///     |Attempt { txn, effects, .. }| {
///         Box::pin(async move {
///             effects.invalidate(request.key());
///             store.write_in(txn, request).await
///         })
///     },
///     AppError::is_retryable,
/// )
/// .await
/// ```
///
/// The future borrows the attempt (`'t`) and whatever the caller has for at least as long as `db`
/// (`'env`), so state is lent to every attempt instead of cloned for each. `async move` takes what
/// it names: bind a reference first, as above, to anything that is not `Copy`.
pub struct Attempt<'t, 'env: 't, S: TransactionSource, X = ()> {
    /// The attempt's transaction, as `S` hands it out.
    pub txn: S::Handle<'t>,
    /// The attempt's own effects.
    pub effects: &'t mut X,
    /// `'env` outlives `'t`: what lets the callback's future borrow the caller's state.
    env: PhantomData<&'t &'env ()>,
}

impl<S: TransactionSource, X> std::fmt::Debug for Attempt<'_, '_, S, X> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Attempt").finish_non_exhaustive()
    }
}

/// The future a retry callback returns: `Box::pin(async move { .. })`.
pub type AttemptFuture<'t, T> = Pin<Box<dyn Future<Output = T> + Send + 't>>;

/// Runs `operation` in a write transaction, and again in a new one while each attempt is known to
/// have rolled back (a deadlock, a serialization failure), the budget of `config` lasts, and
/// `should_retry` selects the error. Use it for database-only work that is correct to run again;
/// with work outside the database use [`with_transaction_effects_retrying`]. A commit that may have
/// succeeded is never run again.
///
/// The callback is rerun only after rollback or a commit failure known to have rolled back the
/// transaction. Any commit error with an uncertain server-side outcome is returned as
/// `DbError::CommitOutcomeUnknown`, because the server may have committed the transaction even
/// though the client did not receive a success response.
///
/// `db` decides what the callback receives as [`Attempt::txn`] ([`TransactionSource`]); there are
/// no effects. It is a connection, never a transaction ([`RootConnection`]).
///
/// Use [`RetryConfig::deadlock`] as the config profile: deadlock and serialization conflicts
/// resolve inside short lock-wait windows, so the fast profile fits.
///
/// # Errors
///
/// Returns an error when transaction setup, execution, or finalization fails.
#[track_caller]
pub fn with_transaction_retrying<'env, S, F, T, E, P>(
    db: &'env S,
    config: &RetryConfig,
    operation: F,
    should_retry: P,
) -> impl Future<Output = Result<T, E>> + Send
where
    S: TransactionSource<Connection: RootConnection> + Sync,
    F: for<'t> FnMut(Attempt<'t, 'env, S>) -> AttemptFuture<'t, Result<T, E>> + Send,
    T: Send,
    E: From<DbError> + Send,
    P: Fn(&E) -> bool + Send,
{
    let span = boundary_span(BoundaryKind::Retry, Location::caller());
    run_attempts(
        db,
        config,
        || (),
        PendingEffects::none,
        operation,
        should_retry,
    )
    .instrument(span)
}

/// [`super::with_transaction_effects`] with the bounded retries of [`with_transaction_retrying`]:
/// each attempt runs in its own transaction with its own effects.
///
/// Every attempt gets a fresh collector from `make_effects` and its own
/// `finish` with that attempt's outcome, so effects recorded by an attempt
/// that rolled back are applied as [`TransactionOutcome::RolledBack`] and
/// never mixed into the attempt that commits. An attempt is retried only when
/// it is known to have rolled back and `should_retry` accepts its error; an
/// unknown commit outcome is never replayed.
///
/// # Errors
///
/// Returns the last attempt's error when it is not retried.
#[track_caller]
pub fn with_transaction_effects_retrying<'env, S, X, M, F, T, E, P>(
    db: &'env S,
    config: &RetryConfig,
    make_effects: M,
    operation: F,
    should_retry: P,
) -> impl Future<Output = Result<T, E>> + Send
where
    S: TransactionSource<Connection: RootConnection> + Sync,
    X: TransactionEffects + Send,
    M: FnMut() -> X + Send,
    F: for<'t> FnMut(Attempt<'t, 'env, S, X>) -> AttemptFuture<'t, Result<T, E>> + Send,
    T: Send,
    E: From<DbError> + Send,
    P: Fn(&E) -> bool + Send,
{
    let span = boundary_span(BoundaryKind::Retry, Location::caller());
    run_attempts(
        db,
        config,
        make_effects,
        PendingEffects::new,
        operation,
        should_retry,
    )
    .instrument(span)
}

/// No effects, for [`with_transaction_retrying`].
impl TransactionEffects for () {
    async fn finish(self, _outcome: TransactionOutcome) {}
}

#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the source, the effects, the callbacks, `T` and `E` are, which the caller chooses"
)]
async fn run_attempts<'env, S, X, M, F, T, E, P>(
    db: &'env S,
    config: &RetryConfig,
    make_effects: M,
    pending_effects: fn() -> PendingEffects,
    operation: F,
    should_retry: P,
) -> Result<T, E>
where
    S: TransactionSource<Connection: RootConnection>,
    X: TransactionEffects,
    M: FnMut() -> X,
    F: for<'t> FnMut(Attempt<'t, 'env, S, X>) -> AttemptFuture<'t, Result<T, E>>,
    E: From<DbError>,
    P: Fn(&E) -> bool,
{
    // One attempts future for both paths: a future of its own for the path without a deadline
    // would take a second slot as large as this one, results and all (#836).
    let cut = config.deadline.map(Cut::new);
    let attempts = attempts(
        db,
        config,
        make_effects,
        pending_effects,
        operation,
        should_retry,
        cut.as_ref(),
    );
    let mut attempts = std::pin::pin!(attempts);
    let Some((deadline, cut)) = config.deadline.zip(cut.as_ref()) else {
        return attempts.await;
    };
    if let Ok(result) = tokio::time::timeout(deadline, &mut attempts).await {
        return result;
    }
    // Not polled from here until the cancel is sent: the session is still the attempt's. From
    // here the attempt never commits: it rolls back, or is dropped at the grace period's end.
    let mut grace_end = tokio::time::Instant::now();
    // SQLite, or a cut between attempts: nothing to cancel, and the attempt is dropped at once,
    // which rolls it back.
    if let (Some(session), Some(pool)) = (cut.fire(), db.connection().cancel_pool()) {
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "a monotonic instant read now plus a constant of seconds cannot overflow"
        )]
        {
            grace_end += CANCEL_GRACE;
        }
        let cancelled = tokio::time::timeout_at(grace_end, session.cancel(pool)).await;
        let reason = match &cancelled {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => Some("the cancel did not finish within the grace period".to_owned()),
        };
        if let Some(reason) = reason {
            aster_forge_logging::warn!(
                reason = reason.as_str(),
                "the cancel of a transaction past its deadline did not reach it; it is dropped \
                 after the grace period, and its locks stay until its statement ends"
            );
        }
    }
    match tokio::time::timeout_at(grace_end, &mut attempts).await {
        Ok(result) => result,
        Err(_) => Err(E::from(cut.past())),
    }
}

#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the source, the effects, the callbacks, `T` and `E` are, which the caller chooses"
)]
async fn attempts<'env, S, X, M, F, T, E, P>(
    db: &'env S,
    config: &RetryConfig,
    mut make_effects: M,
    pending_effects: fn() -> PendingEffects,
    mut operation: F,
    should_retry: P,
    cut: Option<&Cut>,
) -> Result<T, E>
where
    S: TransactionSource<Connection: RootConnection>,
    X: TransactionEffects,
    M: FnMut() -> X,
    F: for<'t> FnMut(Attempt<'t, 'env, S, X>) -> AttemptFuture<'t, Result<T, E>>,
    E: From<DbError>,
    P: Fn(&E) -> bool,
{
    let mut attempt = 1;
    loop {
        // Each await holds only what it needs (#836). A local that was borrowed or partly moved
        // keeps its slot until its scope ends, and a local held across two awaits takes space of
        // its own beside every await: so the attempt ends in this block, before the backoff, and
        // its boundary and result in the inner one, before the commit.
        let delay = {
            let mut effects = make_effects();
            let mut pending = pending_effects();
            let (result, outcome) = 'ended: {
                let ending = {
                    let boundary = match OpenBoundary::begin(db.connection(), attempt).await {
                        Ok(boundary) => boundary,
                        Err(error) => {
                            break 'ended (Err(E::from(error)), TransactionOutcome::RolledBack);
                        }
                    };
                    let watched = match cut {
                        Some(cut) => deadline::Session::of(&boundary.txn)
                            .await
                            .map(|session| cut.attempt_on(session)),
                        None => Ok(()),
                    };
                    let result = match watched {
                        Ok(()) => {
                            operation(Attempt {
                                txn: boundary.open::<S>(),
                                effects: &mut effects,
                                env: PhantomData,
                            })
                            .await
                        }
                        Err(error) => Err(E::from(error)),
                    };
                    // Past the deadline, never commit: whatever the callback made of the cancel
                    // (a swallowed error, a wait off the database), the attempt rolls back.
                    let result = match (cut, result) {
                        (Some(cut), Ok(_)) if cut.fired() => Err(E::from(cut.past_rolled_back())),
                        (_, result) => result,
                    };
                    if let Some(cut) = cut
                        && result.is_ok()
                    {
                        cut.at(DeadlineCut::Commit);
                    }
                    boundary.end(result)
                };
                let ended = ending.await;
                if let Some(cut) = cut {
                    cut.attempt_on(None);
                    cut.at(DeadlineCut::Statement);
                }
                ended
            };
            pending.applying(outcome);
            effects.finish(outcome).await;
            pending.done();
            match result {
                Ok(value) => return Ok(value),
                // The deadline cancelled the statement: whatever the callback made of it, the
                // transaction is past its deadline, and not retried.
                Err(_) if cut.is_some_and(Cut::fired) => {
                    return Err(E::from(DbError::PastDeadline {
                        deadline: config.deadline.unwrap_or_default(),
                        cut: if outcome == TransactionOutcome::CommitOutcomeUnknown {
                            DeadlineCut::Commit
                        } else {
                            DeadlineCut::Statement
                        },
                    }));
                }
                Err(error) => {
                    let Some(delay) =
                        retry_decision(config, attempt, outcome, || should_retry(&error))
                    else {
                        return Err(error);
                    };
                    delay
                }
            }
        };
        tokio::time::sleep(delay).await;
        attempt = attempt.saturating_add(1);
    }
}
