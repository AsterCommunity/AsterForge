//! Retry helpers for transient database operations.
//!
//! Two levels exist:
//!
//! - Multi-statement transactions: [`crate::transaction::with_transaction_retry`] retries the
//!   whole transaction callback and classifies commit outcomes. This is the only retry level
//!   that is safe for transactions.
//! - Connection setup and idempotent single statements (reads, upserts, deletes by key):
//!   [`with_retry`], which retries exactly what [`DbError::is_retryable`] says is transient.
//!
//! Every retryability decision derives from [`crate::database_error_kind`] and driver-native
//! error codes; error message text is never inspected. Non-retryable errors return
//! immediately so application bugs are not hidden behind sleep loops.

use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use std::time::Duration;
use tokio::time::{sleep, timeout};

use crate::{DbError, Result};

/// Retry configuration for async database operations.
///
/// One config type serves every retry level; construct it through a profile
/// ([`RetryConfig::connection`], [`RetryConfig::deadlock`]) and override individual fields
/// when the product needs a different budget.
#[derive(Clone, Copy, Debug)]
pub struct RetryConfig {
    /// Maximum number of retry attempts after the initial attempt.
    pub max_retries: u32,
    /// Base exponential-backoff delay in milliseconds.
    pub base_delay_ms: u64,
    /// Maximum backoff delay in milliseconds.
    pub max_delay_ms: u64,
    /// The whole transaction's deadline, its retries included, for the transaction runners
    /// ([`crate::transaction::with_transaction_retry`], [`crate::transaction::with_effects_retry`]);
    /// [`with_retry`] bounds attempts with its `attempt_timeout` instead. Set it with
    /// [`Self::within`].
    pub deadline: Option<Duration>,
}

impl RetryConfig {
    /// Profile for connection setup and acquisition: the peer may need time to recover,
    /// so back off slowly (3 retries, 100ms base, 5s cap).
    #[must_use]
    pub fn connection() -> Self {
        Self {
            max_retries: 3,
            base_delay_ms: 100,
            max_delay_ms: 5000,
            deadline: None,
        }
    }

    /// Profile for deadlock/serialization-failure retries: lock-wait windows are short,
    /// so retry quickly (3 retries, 5ms base, 50ms cap).
    #[must_use]
    pub fn deadlock() -> Self {
        Self {
            max_retries: 3,
            base_delay_ms: 5,
            max_delay_ms: 50,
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
    /// [`DbError::PastDeadline`] and retries no more. The cancel reaches only this transaction's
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

impl Default for RetryConfig {
    /// Defaults to the [`RetryConfig::connection`] profile.
    fn default() -> Self {
        Self::connection()
    }
}

/// Runs `attempt` until it succeeds, fails with an error that is not
/// [`DbError::is_retryable`], or `config.max_retries` retries are spent, backing off between
/// attempts.
///
/// For connection setup and idempotent single statements only (reads, upserts, deletes by key).
/// **Never use it around a multi-statement transaction**: a deadlock rolls the whole transaction
/// back, and re-running individual statements afterwards executes them in autocommit mode,
/// producing partial writes. Transactions belong in
/// [`crate::transaction::with_transaction_retry`], which retries the entire callback and
/// classifies commit outcomes.
///
/// With `attempt_timeout`, an attempt that runs longer is dropped and retried like a transient
/// failure, and when the last one times out the error is [`DbError::Timeout`]. Pass a timeout
/// only for work that stays safe when a timed-out attempt took effect or keeps running.
/// `operation` (static `snake_case`) names the work in the retry logs and in
/// [`DbError::Timeout`]. Each decision is a DEBUG event: a retry with its delay, or the refusal
/// with its `reason` (`budget_spent`, `not_retryable`); the final error is returned, not logged.
///
/// # Errors
///
/// The error of the last attempt, or [`DbError::Timeout`].
pub async fn with_retry<F, Fut, T>(
    operation: &'static str,
    config: &RetryConfig,
    attempt_timeout: Option<Duration>,
    attempt: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    retry(operation, Notice::Debug, config, attempt_timeout, attempt).await
}

/// [`with_retry`] for connection setup at startup (`connect`, `connect_reader`), without an
/// attempt timeout: each retry is a WARN, the operator's sign that the database is not reachable
/// yet. The attempts are bounded, so the WARNs are too.
pub(crate) async fn with_connect_retry<F, Fut, T>(
    operation: &'static str,
    config: &RetryConfig,
    attempt: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    retry(operation, Notice::Warn, config, None, attempt).await
}

/// The level of a retry event: WARN only for connection setup at startup.
#[derive(Clone, Copy)]
enum Notice {
    Debug,
    Warn,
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
fn refusal(retry: u32, config: &RetryConfig, retryable: bool) -> Option<Refusal> {
    if retry >= config.max_retries {
        Some(Refusal::BudgetSpent)
    } else if retryable {
        None
    } else {
        Some(Refusal::NotRetryable)
    }
}

async fn retry<F, Fut, T>(
    operation: &'static str,
    notice: Notice,
    config: &RetryConfig,
    attempt_timeout: Option<Duration>,
    mut attempt: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let max_attempts = config.max_retries.saturating_add(1);
    let mut retry = 0_u32;
    loop {
        let (result, timed_out) = match attempt_timeout {
            Some(attempt_timeout) => match timeout(attempt_timeout, attempt()).await {
                Ok(result) => (result, false),
                Err(_) => (
                    Err(DbError::Timeout {
                        operation,
                        attempt_timeout,
                    }),
                    true,
                ),
            },
            None => (attempt().await, false),
        };
        let error = match result {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let outcome = if timed_out { "timed_out" } else { "failed" };
        if let Some(refusal) = refusal(retry, config, timed_out || error.is_retryable()) {
            aster_forge_logging::debug!(
                operation,
                attempt = retry + 1,
                max_attempts,
                outcome,
                error_kind = error.error_kind(),
                reason = refusal.as_str(),
                "database operation not retried"
            );
            return Err(error);
        }
        let delay = calculate_delay(config, retry);
        let delay_ms = duration_to_u64_millis_saturating(delay);
        let error_kind = error.error_kind();
        let error: &dyn std::error::Error = &error;
        match notice {
            Notice::Warn => aster_forge_logging::warn!(
                operation,
                attempt = retry + 1,
                max_attempts,
                delay_ms,
                outcome,
                error_kind,
                error,
                "retrying database operation"
            ),
            Notice::Debug => aster_forge_logging::debug!(
                operation,
                attempt = retry + 1,
                max_attempts,
                delay_ms,
                outcome,
                error_kind,
                error,
                "retrying database operation"
            ),
        }
        sleep(delay).await;
        retry += 1;
    }
}

fn calculate_delay(config: &RetryConfig, attempt: u32) -> Duration {
    use aster_forge_utils::backoff::{cap_delay, exponential_delay, randomized_jitter};

    let raw = exponential_delay(Duration::from_millis(config.base_delay_ms), attempt);
    cap_delay(
        randomized_jitter(raw, 50, 150),
        Duration::from_millis(config.max_delay_ms),
    )
}

#[cfg(test)]
mod tests;
