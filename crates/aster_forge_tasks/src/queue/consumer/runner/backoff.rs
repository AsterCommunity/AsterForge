//! The consumer runner's adaptive idle and error backoff between claims.

use std::time::Duration;

/// Minimum backoff used after a dispatch iteration returns an error.
pub(super) const BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP: Duration = Duration::from_secs(5);

/// Reason a dispatch loop is about to run an iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackgroundTaskDispatchTrigger {
    /// Regular timer-based polling.
    Timer,
    /// Product wakeup signal, usually emitted after enqueueing a task.
    Wakeup,
}

impl BackgroundTaskDispatchTrigger {
    /// Returns the stable lowercase name logged as `trigger`.
    #[must_use]
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Timer => "timer",
            Self::Wakeup => "wakeup",
        }
    }
}

/// Activity summary returned by one dispatch iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BackgroundTaskDispatchIteration {
    has_activity: bool,
    failed: bool,
}

impl BackgroundTaskDispatchIteration {
    /// Creates an idle dispatch iteration.
    #[must_use]
    pub(super) const fn idle() -> Self {
        Self {
            has_activity: false,
            failed: false,
        }
    }

    /// Creates a dispatch iteration that claimed or completed work.
    #[must_use]
    pub(super) const fn active() -> Self {
        Self {
            has_activity: true,
            failed: false,
        }
    }

    /// Creates a dispatch iteration that failed.
    #[must_use]
    pub(super) const fn failed() -> Self {
        Self {
            has_activity: false,
            failed: true,
        }
    }
}

/// Adaptive idle backoff for background task dispatch workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BackgroundTaskDispatchBackoff {
    idle_interval: Duration,
    last_error: bool,
}

impl BackgroundTaskDispatchBackoff {
    /// Creates a dispatch backoff state using the current runtime intervals.
    #[must_use]
    pub(super) fn new(base_interval: Duration, max_interval: Duration) -> Self {
        Self {
            idle_interval: effective_dispatch_base_interval(base_interval, max_interval),
            last_error: false,
        }
    }

    /// Returns the sleep duration for the next dispatch loop wait.
    #[must_use]
    pub(super) fn sleep_duration(
        &self,
        base_interval: Duration,
        max_interval: Duration,
    ) -> Duration {
        let base_interval = effective_dispatch_base_interval(base_interval, max_interval);
        let max_interval = effective_dispatch_max_interval(base_interval, max_interval);
        if self.last_error {
            return base_interval.max(BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP);
        }
        self.idle_interval.max(base_interval).min(max_interval)
    }

    /// Records the last dispatch iteration and updates the idle/error backoff state.
    pub(super) fn record_iteration(
        &mut self,
        trigger: BackgroundTaskDispatchTrigger,
        iteration: BackgroundTaskDispatchIteration,
        base_interval: Duration,
        max_interval: Duration,
    ) {
        let base_interval = effective_dispatch_base_interval(base_interval, max_interval);
        let max_interval = effective_dispatch_max_interval(base_interval, max_interval);
        if iteration.failed {
            self.idle_interval = base_interval;
            self.last_error = true;
            return;
        }
        if iteration.has_activity || matches!(trigger, BackgroundTaskDispatchTrigger::Wakeup) {
            self.idle_interval = base_interval;
            self.last_error = false;
            return;
        }
        self.idle_interval = self
            .idle_interval
            .max(base_interval)
            .saturating_mul(2)
            .min(max_interval);
        self.last_error = false;
    }
}

/// Returns the effective dispatch base interval, enforcing a one-second minimum.
#[must_use]
pub(super) fn effective_dispatch_base_interval(
    base_interval: Duration,
    _max_interval: Duration,
) -> Duration {
    if base_interval.is_zero() {
        return Duration::from_secs(1);
    }
    base_interval
}

/// Returns the effective maximum dispatch interval.
#[must_use]
pub(super) fn effective_dispatch_max_interval(
    base_interval: Duration,
    max_interval: Duration,
) -> Duration {
    max_interval.max(base_interval)
}

#[cfg(test)]
mod tests;
