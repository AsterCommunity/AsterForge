//! What the worker logs about its lanes (#294): shapes only, never the sink's error or a record.

use aster_forge_utils::numbers::duration_to_u64_millis_saturating;

use super::retry::{Alert, LaneFailure};

/// One failure to log, taken from the lane so that it is logged outside the state lock.
pub(super) struct FailureReport {
    alert: Alert,
    lane: &'static str,
    class: &'static str,
    cause: &'static str,
    reason: Option<&'static str>,
    native_code: Option<String>,
    records: usize,
    /// `None` when the write is not retried.
    failures: Option<u32>,
    held_ms: u64,
}

impl FailureReport {
    pub(super) fn new<E>(alert: Alert, lane: &'static str, held: &LaneFailure<E>) -> Self {
        Self {
            alert,
            lane,
            class: held.failure.class.as_str(),
            cause: held.failure.cause.as_str(),
            reason: held.failure.reason,
            native_code: held.failure.native_code.clone(),
            records: held.records,
            failures: held.retry.map(|retry| retry.failures),
            held_ms: duration_to_u64_millis_saturating(held.since.elapsed()),
        }
    }

    pub(super) fn log(&self) {
        let Self {
            alert,
            lane,
            class,
            cause,
            reason,
            records,
            failures,
            held_ms,
            ..
        } = *self;
        let native_code = self.native_code.as_deref();
        match (alert, failures) {
            (Alert::Error, Some(failures)) => aster_forge_logging::error!(
                lane,
                class,
                cause,
                reason,
                native_code,
                records,
                failures,
                held_ms,
                "buffered writer lane is held; its records wait in memory until the write succeeds"
            ),
            (Alert::Error, None) => aster_forge_logging::error!(
                lane,
                class,
                cause,
                reason,
                native_code,
                records,
                "buffered writer lane is blocked until the writer stops; its write may have committed and is not repeated"
            ),
            (Alert::Warn, Some(_)) => aster_forge_logging::warn!(
                lane,
                class,
                cause,
                reason,
                native_code,
                records,
                "buffered writer write failed; retrying with backoff while later records of the lane wait"
            ),
            (Alert::Warn, None) => aster_forge_logging::warn!(
                lane,
                class,
                cause,
                reason,
                native_code,
                records,
                "buffered writer stopped with a failed write; its records stay unconfirmed"
            ),
            (Alert::Debug, failures) => aster_forge_logging::debug!(
                lane,
                class,
                cause,
                reason,
                native_code,
                records,
                failures,
                "buffered writer write failed; retrying with backoff"
            ),
        }
    }
}
