//! The outbox's retry decision: what a failed delivery attempt leads to, from its typed
//! [`MailDeliveryError`] and the attempt count, and the backoff between attempts.

use crate::MailDeliveryError;

/// Default maximum stored delivery error length.
pub const DEFAULT_ERROR_MAX_LEN: usize = 1024;

/// Retry and truncation policy for an outbox dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxRetryPolicy {
    /// Maximum number of delivery attempts before permanent failure.
    pub max_attempts: i32,
    /// Maximum stored error string length, counted in Unicode scalar values. The stored error
    /// is the failure's fixed `Display` ([`MailDeliveryError`]), which is already short.
    pub max_error_len: usize,
}

/// Decision returned after a mail delivery attempt fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailOutboxDeliveryFailureDecision {
    /// The row should be moved to a terminal failure state: the failure is permanent
    /// ([`MailDeliveryError::is_permanent`]), or the row exhausted its delivery attempts.
    PermanentFailure {
        /// Attempt count that should be persisted on the outbox row.
        attempt_count: i32,
        /// The failure's fixed description (kind and SMTP reply code, never server text or an
        /// address), truncated to the policy's cap.
        error_message: String,
    },
    /// The row should be scheduled for another delivery attempt.
    Retry {
        /// Attempt count that should be persisted on the outbox row.
        attempt_count: i32,
        /// Delay before the next delivery attempt, in seconds.
        retry_delay_secs: i64,
        /// The failure's fixed description, as for [`Self::PermanentFailure`].
        error_message: String,
    },
}

impl MailOutboxRetryPolicy {
    /// Creates a retry policy.
    #[must_use]
    pub const fn new(max_attempts: i32, max_error_len: usize) -> Self {
        Self {
            max_attempts,
            max_error_len,
        }
    }

    /// Returns whether `attempt_count` should permanently fail.
    #[must_use]
    pub const fn should_permanently_fail(&self, attempt_count: i32) -> bool {
        attempt_count >= self.max_attempts
    }

    /// Returns the delay before the next delivery retry.
    #[must_use]
    pub const fn retry_delay_secs(&self, attempt_count: i32) -> i64 {
        retry_delay_secs(attempt_count)
    }

    /// Truncates a delivery error according to this policy.
    #[must_use]
    pub fn truncate_error(&self, error: &str) -> String {
        truncate_error(error, self.max_error_len)
    }

    /// Decides what a failed delivery attempt leads to: a permanent failure
    /// ([`MailDeliveryError::is_permanent`], an SMTP 5yz refusal or an unparsable recipient)
    /// fails the row at once, whatever attempts are left; any other failure is retried with
    /// the backoff until `attempt_count` reaches [`Self::max_attempts`](Self#structfield.max_attempts).
    ///
    /// `attempt_count` should be the post-delivery attempt count that the
    /// product crate will persist on the outbox row. The decision's `error_message` is
    /// `error`'s `Display`, fixed text that never holds server text or an address.
    #[must_use]
    pub fn delivery_failure_decision(
        &self,
        attempt_count: i32,
        error: &MailDeliveryError,
    ) -> MailOutboxDeliveryFailureDecision {
        let error_message = self.truncate_error(&error.to_string());
        if error.is_permanent() || self.should_permanently_fail(attempt_count) {
            MailOutboxDeliveryFailureDecision::PermanentFailure {
                attempt_count,
                error_message,
            }
        } else {
            MailOutboxDeliveryFailureDecision::Retry {
                attempt_count,
                retry_delay_secs: self.retry_delay_secs(attempt_count),
                error_message,
            }
        }
    }
}

/// Returns the default mail delivery retry delay for an attempt count.
#[must_use]
pub const fn retry_delay_secs(attempt_count: i32) -> i64 {
    match attempt_count {
        1 => 5,
        2 => 15,
        3 => 60,
        4 => 300,
        5 => 900,
        _ => 1800,
    }
}

/// Truncates an error string without splitting UTF-8 code points.
#[must_use]
pub fn truncate_error(error: &str, max_len: usize) -> String {
    error.chars().take(max_len).collect()
}
