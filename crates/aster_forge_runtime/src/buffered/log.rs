//! What the worker logs about its lanes (#294); never the sink's error.

use super::{BufferedWriterRetry, Core, WriteFailure};

impl<T, E> Core<T, E> {
    /// Logs one batch lane failure, edge-triggered: the first failure of a run at WARN, failed
    /// retries at DEBUG. A failure that is not retried is a WARN of its own, also when it ends a
    /// run of retries: from then on the lane stays blocked.
    pub(super) fn log_batch_failure(
        &self,
        batch: usize,
        failure: &WriteFailure<E>,
        retry: Option<BufferedWriterRetry>,
    ) {
        let (class, cause) = (failure.class.as_str(), failure.cause.as_str());
        let first = self.batch_failures.failed();
        let Some(BufferedWriterRetry { failures, .. }) = retry else {
            aster_forge_logging::warn!(
                class,
                cause,
                batch,
                "buffered writer batch write failed and is not retried; its records stay queued and later batches wait"
            );
            return;
        };
        if first {
            aster_forge_logging::warn!(
                class,
                cause,
                batch,
                "buffered writer batch write failed; retrying with backoff while later batches wait"
            );
        } else {
            aster_forge_logging::debug!(
                class,
                cause,
                batch,
                failures,
                "buffered writer batch write failed again; retrying with backoff"
            );
        }
    }

    /// Logs one direct lane failure no caller received (#294 P1 leaves a returned one to the
    /// caller), with the levels of [`Self::log_batch_failure`].
    pub(super) fn log_direct_failure(
        failure: &WriteFailure<E>,
        retry: Option<BufferedWriterRetry>,
    ) {
        let (class, cause) = (failure.class.as_str(), failure.cause.as_str());
        match retry {
            None => aster_forge_logging::warn!(
                class,
                cause,
                "buffered writer direct write failed and is not retried; its record keeps the overflow slot"
            ),
            Some(BufferedWriterRetry { failures: 1, .. }) => aster_forge_logging::warn!(
                class,
                cause,
                "buffered writer direct write failed; retrying with backoff"
            ),
            Some(BufferedWriterRetry { failures, .. }) => aster_forge_logging::debug!(
                class,
                cause,
                failures,
                "buffered writer direct write failed again; retrying with backoff"
            ),
        }
    }
}
