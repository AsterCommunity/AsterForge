//! The pass-by-pass dispatch engine, test support only (feature `test-support`): a product test
//! steps its queue deterministically with it. Production runs claimed tasks through a consumer's
//! runner, which stops claiming at shutdown.

use std::future::Future;
use std::time::Duration;

use futures::stream::{self, StreamExt};

use super::{DispatchStats, TaskDispatchOutcome};

/// Runs item handlers with a bounded number of in-flight futures.
///
/// Claimed task batches are already capacity-checked by lane claiming. This helper only preserves
/// the product's requested upper bound while letting independent task futures finish out of order.
pub(super) async fn run_with_concurrency_limit<T, O, F, Fut>(
    items: Vec<T>,
    limit: usize,
    handler: F,
) -> Vec<O>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = O>,
{
    stream::iter(items.into_iter().map(handler))
        .buffer_unordered(limit.max(1))
        .collect()
        .await
}

/// Runs an already claimed task batch and aggregates task execution outcomes.
///
/// The batch is sorted before execution so products can preserve stable created-at/id ordering
/// while still allowing individual task futures to finish out of order.
///
/// # Errors
///
/// Returns the handler error from a claimed task that does not complete successfully.
pub(crate) async fn run_claimed_task_batch<T, SortKey, Error, SortFn, HandlerFn, HandlerFut>(
    mut claimed_tasks: Vec<T>,
    sort_key: SortFn,
    handler: HandlerFn,
) -> std::result::Result<DispatchStats, Error>
where
    SortKey: Ord,
    SortFn: FnMut(&T) -> SortKey,
    HandlerFn: FnMut(T) -> HandlerFut,
    HandlerFut: Future<Output = std::result::Result<TaskDispatchOutcome, Error>>,
{
    let concurrency = claimed_tasks.len().max(1);
    claimed_tasks.sort_by_key(sort_key);

    let results = run_with_concurrency_limit(claimed_tasks, concurrency, handler).await;
    let mut stats = DispatchStats::default();
    let mut first_error = None;

    for result in results {
        match result {
            Ok(outcome) => stats.add_outcome(outcome),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    if let Some(first_error) = first_error {
        return Err(first_error);
    }

    Ok(stats)
}

/// Test support (feature `test-support`, `[dev-dependencies]` only): drains a dispatcher pass by
/// pass until it has no claimed work and no active processing tasks, so a product test steps its
/// queue deterministically.
///
/// Production never drains this way: it claims new work at every pass. A running consumer
/// ([`BackgroundTaskComponent::consumer`](crate::BackgroundTaskComponent::consumer)) stops
/// claiming at shutdown, finishes its running tasks and is joined in the component's shutdown
/// phase.
///
/// # Errors
///
/// Returns an error when dispatching or counting remaining work fails.
pub async fn drain_dispatcher<DispatchFn, DispatchFut, CountFn, CountFut, Error>(
    max_rounds: usize,
    processing_poll_interval: Duration,
    mut dispatch_due: DispatchFn,
    mut count_processing: CountFn,
) -> std::result::Result<DispatchStats, Error>
where
    DispatchFn: FnMut() -> DispatchFut,
    DispatchFut: Future<Output = std::result::Result<DispatchStats, Error>>,
    CountFn: FnMut() -> CountFut,
    CountFut: Future<Output = std::result::Result<u64, Error>>,
{
    let mut total = DispatchStats::default();
    aster_forge_logging::trace!("draining background task dispatcher");

    for _ in 0..max_rounds {
        let stats = dispatch_due().await?;
        let claimed = stats.claimed;
        total.add(stats);
        if claimed > 0 {
            continue;
        }

        if count_processing().await? == 0 {
            aster_forge_logging::trace!(
                "background task drain finished because no tasks are processing"
            );
            break;
        }

        tokio::time::sleep(processing_poll_interval).await;
    }

    aster_forge_logging::debug!(
        claimed = total.claimed,
        succeeded = total.succeeded,
        retried = total.retried,
        failed = total.failed,
        "background task dispatcher drain completed"
    );
    Ok(total)
}
