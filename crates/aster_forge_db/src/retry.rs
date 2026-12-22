//! The retry budget of the transaction runners.
//!
//! [`RetryConfig`] bounds [`crate::transaction::with_transaction_retrying`] and
//! [`crate::transaction::with_transaction_effects_retrying`], which run the whole transaction again
//! after a failure known to have rolled back, and never after an unknown commit outcome. A
//! transaction is the only unit Forge retries: re-running single statements of a transaction that a
//! deadlock rolled back would run them in autocommit mode, a partial write. Connection setup at
//! startup retries inside this crate.
//!
//! Every retryability decision derives from [`crate::database_error_kind`] and driver-native
//! error codes; error message text is never inspected. Non-retryable errors return
//! immediately so application bugs are not hidden behind sleep loops.

use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use std::time::Duration;
use tokio::time::sleep;

use crate::{DatabaseErrorKind, DbError, DriverError};

/// The retry budget of a transaction runner: how many times to run it again and how long to
/// back off, and optionally a deadline on the whole transaction.
///
/// Start from [`RetryConfig::deadlock`] and override fields when the product needs a different
/// budget.
#[derive(Clone, Copy, Debug)]
pub struct RetryConfig {
    /// Maximum number of retry attempts after the initial attempt.
    pub max_retries: u32,
    /// Base exponential-backoff delay.
    pub base_delay: Duration,
    /// Maximum backoff delay.
    pub max_delay: Duration,
    /// The whole transaction's deadline, its retries included. Set it with [`Self::within`].
    pub deadline: Option<Duration>,
}

impl RetryConfig {
    /// Connection setup at startup: the peer may need time to recover, so back off slowly
    /// (3 retries, 100 ms base, 5 s cap).
    pub(crate) const fn connection() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(5),
            deadline: None,
        }
    }

    /// Profile for deadlock/serialization-failure retries: lock-wait windows are short,
    /// so retry quickly (3 retries, 5 ms base, 50 ms cap).
    #[must_use]
    pub const fn deadlock() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(50),
            deadline: None,
        }
    }

    /// This config with a deadline on the whole transaction, retries included. When it passes,
    /// the runner cancels the statement in flight on the server from a fresh connection outside
    /// the pool (`PostgreSQL` `pg_cancel_backend`, `MySQL` `KILL QUERY`, both allowed on the
    /// user's own sessions without extra privileges), so the statement fails and its locks go at
    /// once, even when every pool connection is waiting. From the deadline on the attempt never
    /// commits: it rolls back even if its callback returns `Ok` (it swallowed the cancelled
    /// statement's error, or it waited off the database), and the runner returns
    /// [`crate::DbError::PastDeadline`] and retries no more. The cancel reaches only this transaction's
    /// session: the runner holds its connection until the transaction ends. Each cancel opens a
    /// connection of its own, so the server needs headroom: room for as many cancels as
    /// transactions with a deadline may be cut at once, above the sum of every process's pool
    /// size; without it a cancel finds no slot (logged as such) and falls back to the drop. A
    /// cancel, its connect included, gets 5 seconds; then the transaction is dropped, which does not free its
    /// locks on the server until its statement ends (a pooler that rewrites `KILL`, such as
    /// `ProxySQL`, ends up here; `PgBouncer` passes the cancel on). `SQLite` has no cancel: the
    /// runner drops the transaction at the deadline, and the statement in flight ends within the
    /// connection's busy timeout; a waiting `SQLite` transaction holds no lock others wait on.
    #[must_use]
    pub const fn within(self, deadline: Duration) -> Self {
        Self {
            deadline: Some(deadline),
            ..self
        }
    }
}

/// Runs `attempt` for connection setup at startup (`connect`, `connect_reader`) until it succeeds,
/// fails with an error that is not [`crate::DbError::is_retryable`], or `config.max_retries` retries are
/// spent, backing off between attempts. Each retry is a WARN, the operator's sign that the
/// database is not reachable yet; the attempts are bounded, so the WARNs are too. The refusal is
/// a DEBUG event with its `reason` (`budget_spent`, `not_retryable`); the final error is
/// returned, not logged.
pub(crate) async fn with_connect_retry<F, Fut, T, E>(
    operation: &'static str,
    config: &RetryConfig,
    mut attempt: F,
) -> std::result::Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, E>>,
    E: ConnectFailure,
{
    let max_attempts = config.max_retries.saturating_add(1);
    let mut retry = 0_u32;
    loop {
        let error = match attempt().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if let Some(refusal) = refusal(retry, config, || error.is_retryable()) {
            aster_forge_logging::debug!(
                operation,
                attempt = retry.saturating_add(1),
                max_attempts,
                error_kind = error.error_kind(),
                reason = refusal.as_str(),
                "database operation not retried"
            );
            return Err(error);
        }
        let delay = calculate_delay(config, retry);
        let delay_ms = duration_to_u64_millis_saturating(delay);
        let error_kind = error.error_kind();
        {
            // Scoped so the borrow ends before the sleep: `&dyn Error` is not `Send`, and the
            // connection futures (`DatabaseOpen::open`) must be.
            let error: &dyn std::error::Error = &error;
            aster_forge_logging::warn!(
                operation,
                attempt = retry.saturating_add(1),
                max_attempts,
                delay_ms,
                error_kind,
                error,
                "retrying database operation"
            );
        }
        sleep(delay).await;
        retry = retry.saturating_add(1);
    }
}

/// A failed connection attempt, as [`with_connect_retry`] classifies and logs it: the connect of
/// [`DatabaseOpen::open`](crate::DatabaseOpen::open) fails with a [`DriverError`], the tests'
/// attempts with any [`DbError`].
pub(crate) trait ConnectFailure: std::error::Error + 'static {
    /// Whether another attempt may succeed ([`DbError::is_retryable`]).
    fn is_retryable(&self) -> bool;
    /// The `error_kind` log field.
    fn error_kind(&self) -> &'static str;
}

impl ConnectFailure for DbError {
    fn is_retryable(&self) -> bool {
        Self::is_retryable(self)
    }

    fn error_kind(&self) -> &'static str {
        Self::error_kind(self)
    }
}

impl ConnectFailure for DriverError {
    fn is_retryable(&self) -> bool {
        crate::driver_is_retryable(self)
    }

    fn error_kind(&self) -> &'static str {
        self.kind()
            .map_or("unclassified", DatabaseErrorKind::as_str)
    }
}

/// Why a failed attempt is not retried, the `reason` log field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Refusal {
    BudgetSpent,
    NotRetryable,
}

impl Refusal {
    const fn as_str(self) -> &'static str {
        match self {
            Self::BudgetSpent => "budget_spent",
            Self::NotRetryable => "not_retryable",
        }
    }
}

/// Whether the failed attempt number `retry` (0-based) runs again: the budget is checked before
/// the error.
fn refusal(retry: u32, config: &RetryConfig, retryable: impl FnOnce() -> bool) -> Option<Refusal> {
    if retry >= config.max_retries {
        Some(Refusal::BudgetSpent)
    } else if retryable() {
        None
    } else {
        Some(Refusal::NotRetryable)
    }
}

/// The backoff before the next attempt, shared by connection setup retries and transaction
/// retries: exponential from `base_delay`, 50-150% jitter so contenders that failed together do
/// not retry in step, then the hard `max_delay` cap.
pub(crate) fn calculate_delay(config: &RetryConfig, attempt: u32) -> Duration {
    use aster_forge_utils::backoff::{cap_delay, exponential_delay, randomized_jitter};

    let raw = exponential_delay(config.base_delay, attempt);
    cap_delay(randomized_jitter(raw, 50, 150), config.max_delay)
}

#[cfg(test)]
mod tests;
