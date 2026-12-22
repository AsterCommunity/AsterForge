//! Shutdown budgets shared by task consumers and the background-task component.
//!
//! The defaults line up: a consumer drains for [`DEFAULT_CONSUMER_DRAIN_TIMEOUT`], cancels for
//! [`DEFAULT_CONSUMER_CANCELLATION_TIMEOUT`], and the component's join waits
//! [`CONSUMER_JOIN_MARGIN`] past that budget; the generic [`BACKGROUND_TASK_SHUTDOWN_GRACE`] is
//! the same 30 seconds (20 + 5 + 5).

use std::time::Duration;

/// Default time budget for in-flight tasks to finish before cancellation is requested.
pub(crate) const DEFAULT_CONSUMER_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

/// Default time budget for cooperative cancellation to complete after the drain phase.
pub(crate) const DEFAULT_CONSUMER_CANCELLATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Default grace period used when shutting down background workers.
pub const BACKGROUND_TASK_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// Extra time a consumer group's join waits past the consumer's own shutdown budget
/// (`drain_timeout + cancellation_timeout`): the runner aborts and joins its leftover work at
/// that budget, so this covers only that final join.
#[cfg(feature = "runtime-component")]
pub(crate) const CONSUMER_JOIN_MARGIN: Duration = Duration::from_secs(5);

#[cfg(all(test, feature = "runtime-component"))]
mod tests {
    use super::*;

    #[test]
    fn default_consumer_budget_plus_margin_equals_the_background_grace() {
        assert_eq!(
            DEFAULT_CONSUMER_DRAIN_TIMEOUT
                .saturating_add(DEFAULT_CONSUMER_CANCELLATION_TIMEOUT)
                .saturating_add(CONSUMER_JOIN_MARGIN),
            BACKGROUND_TASK_SHUTDOWN_GRACE
        );
    }
}
