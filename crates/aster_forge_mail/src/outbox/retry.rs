//! The outbox's retry decision: what a failed delivery attempt leads to, from its typed
//! `MailDeliveryError` and the attempt count, and the backoff between attempts.

use aster_forge_utils::text::FreeText;

#[cfg(feature = "runtime-component")]
use crate::MailDeliveryError;

/// Default maximum stored delivery error length.
pub const DEFAULT_ERROR_MAX_LEN: usize = 1024;

/// Retry and truncation policy for an outbox dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxRetryPolicy {
    /// Maximum number of delivery attempts before permanent failure. Private so the only
    /// constructor is [`Self::new`], which validates the budget.
    max_attempts: i32,
    /// Maximum stored error string length, counted in Unicode scalar values. The stored error
    /// is the failure's fixed `Display` ([`MailDeliveryError`](crate::MailDeliveryError)), which is already short.
    max_error_len: usize,
}

/// Why [`MailOutboxRetryPolicy::new`] refused a retry policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MailOutboxRetryPolicyError {
    /// The attempt budget is zero or negative: every delivery would land in a terminal
    /// failure on its first transient error, with no retry at all.
    #[error("the mail outbox retry policy must allow at least one delivery attempt")]
    NoAttempts,
    /// The stored-error cap is zero: every failed delivery would store an empty error, hiding
    /// the failure from operators.
    #[error("the mail outbox retry policy must keep at least one character of a delivery error")]
    NoErrorLength,
}

/// Decision returned after a mail delivery attempt fails.
#[cfg(feature = "runtime-component")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MailOutboxDeliveryFailureDecision {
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

#[cfg(feature = "runtime-component")]
impl MailOutboxDeliveryFailureDecision {
    /// The decision as a static `snake_case` string, for the `decision` log field.
    #[must_use]
    pub(crate) const fn as_str(&self) -> &'static str {
        match self {
            Self::PermanentFailure { .. } => "permanent_failure",
            Self::Retry { .. } => "retry",
        }
    }
}

impl MailOutboxRetryPolicy {
    /// Validates a retry policy. Build it once at startup, so a refused value stops the
    /// startup instead of silently ending every delivery on its first transient failure.
    ///
    /// # Errors
    ///
    /// [`MailOutboxRetryPolicyError::NoAttempts`] when `max_attempts` is zero or negative, and
    /// [`MailOutboxRetryPolicyError::NoErrorLength`] when `max_error_len` is zero.
    pub const fn new(
        max_attempts: i32,
        max_error_len: usize,
    ) -> Result<Self, MailOutboxRetryPolicyError> {
        if max_attempts < 1 {
            return Err(MailOutboxRetryPolicyError::NoAttempts);
        }
        if max_error_len == 0 {
            return Err(MailOutboxRetryPolicyError::NoErrorLength);
        }
        Ok(Self {
            max_attempts,
            max_error_len,
        })
    }

    /// The attempt budget `new` validated.
    #[must_use]
    pub const fn max_attempts(&self) -> i32 {
        self.max_attempts
    }

    /// The stored-error cap `new` accepted.
    #[must_use]
    pub const fn max_error_len(&self) -> usize {
        self.max_error_len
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

    /// A delivery error as the outbox stores it: at most [`Self::max_error_len`](Self#structfield.max_error_len)
    /// characters, NUL replaced ([`FreeText`], #713).
    #[must_use]
    pub fn truncate_error(&self, error: &str) -> String {
        FreeText::chars(error, self.max_error_len).into_string()
    }

    /// Decides what a failed delivery attempt leads to: a permanent failure
    /// ([`MailDeliveryError::is_permanent`], an SMTP 5yz refusal or an unparsable recipient)
    /// fails the row at once, whatever attempts are left; any other failure is retried with
    /// the backoff until `attempt_count` reaches [`Self::max_attempts`](Self#structfield.max_attempts).
    ///
    /// `attempt_count` should be the post-delivery attempt count that the
    /// product crate will persist on the outbox row. The decision's `error_message` is
    /// `error`'s `Display`, fixed text that never holds server text or an address.
    #[cfg(feature = "runtime-component")]
    #[must_use]
    pub(crate) fn delivery_failure_decision(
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

/// Logs what a failed attempt led to and why, inside the dispatcher's `mail_outbox_delivery`
/// span (which names the row and the attempt): the decision, the attempt budget, the failure's
/// kind and, for a retry, its delay. Never the error text: the outcome event after the mark has
/// it.
#[cfg(feature = "runtime-component")]
pub(super) fn log_decision(
    policy: &MailOutboxRetryPolicy,
    decision: &MailOutboxDeliveryFailureDecision,
    error: &MailDeliveryError,
) {
    // Absent for a permanent failure.
    let retry_delay_ms = match decision {
        MailOutboxDeliveryFailureDecision::Retry {
            retry_delay_secs, ..
        } => Some(
            u64::try_from(*retry_delay_secs)
                .unwrap_or(0)
                .saturating_mul(1000),
        ),
        MailOutboxDeliveryFailureDecision::PermanentFailure { .. } => None,
    };
    aster_forge_logging::debug!(
        decision = decision.as_str(),
        max_attempts = policy.max_attempts,
        error_kind = error.error_kind(),
        permanent = error.is_permanent(),
        retry_delay_ms,
        "mail outbox delivery failure decided"
    );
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
