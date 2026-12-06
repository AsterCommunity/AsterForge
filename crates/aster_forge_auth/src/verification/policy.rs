//! How long a token lives ([`Lifetime`]) and how a code is shaped ([`CodePolicy`]).

use chrono::{DateTime, Utc};

use super::error::{Result, VerificationField, VerificationFieldProblem, invalid};

/// Longest token lifetime: 30 days.
pub const MAX_LIFETIME_SECS: u32 = 30 * 24 * 60 * 60;

/// Fewest digits of a code.
pub const MIN_CODE_DIGITS: u8 = 6;
/// Most digits of a code.
pub const MAX_CODE_DIGITS: u8 = 10;
/// Most attempts a code allows.
pub const MAX_CODE_ATTEMPTS: u8 = 20;

/// How long a token is valid after the store issues it, in whole seconds (1 to
/// [`MAX_LIFETIME_SECS`]), and optionally the latest expiry the caller allows
/// ([`Self::not_after`]). The store reads its clock after its lock and stores microseconds: a
/// token issued at `now` expires at `min(now + secs, not_after)` (`not_after` truncated to
/// microseconds), so it is live through the microsecond before that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lifetime {
    secs: u32,
    not_after: Option<DateTime<Utc>>,
}

impl Lifetime {
    /// A lifetime of `secs` seconds.
    ///
    /// # Errors
    ///
    /// [`super::VerificationStoreError::InvalidEntry`] outside 1 to [`MAX_LIFETIME_SECS`].
    pub const fn from_secs(secs: u32) -> Result<Self> {
        if secs == 0 || secs > MAX_LIFETIME_SECS {
            return Err(invalid(
                VerificationField::Lifetime,
                VerificationFieldProblem::OutOfRange {
                    min: 1,
                    max: MAX_LIFETIME_SECS as u64,
                },
            ));
        }
        Ok(Self {
            secs,
            not_after: None,
        })
    }

    /// The same lifetime, never expiring after `cap` (a flow's own expiry, say). The store
    /// refuses to issue when the result is not after its current time
    /// ([`super::VerificationFieldProblem::NotInTheFuture`]).
    #[must_use]
    pub const fn not_after(self, cap: DateTime<Utc>) -> Self {
        Self {
            not_after: Some(cap),
            ..self
        }
    }

    /// The lifetime in seconds.
    #[must_use]
    pub const fn as_secs(self) -> u32 {
        self.secs
    }

    /// The latest expiry, if capped.
    #[must_use]
    pub const fn cap(self) -> Option<DateTime<Utc>> {
        self.not_after
    }
}

/// The shape of an issued code: [`MIN_CODE_DIGITS`] to [`MAX_CODE_DIGITS`] decimal digits,
/// 1 to [`MAX_CODE_ATTEMPTS`] attempts, and its [`Lifetime`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodePolicy {
    digits: u8,
    max_attempts: u8,
    ttl: Lifetime,
}

impl CodePolicy {
    /// A policy of `digits` digits and `max_attempts` attempts, valid for `ttl`.
    ///
    /// # Errors
    ///
    /// [`super::VerificationStoreError::InvalidEntry`] for digits or attempts out of range.
    pub const fn new(digits: u8, max_attempts: u8, ttl: Lifetime) -> Result<Self> {
        if digits < MIN_CODE_DIGITS || digits > MAX_CODE_DIGITS {
            return Err(invalid(
                VerificationField::CodeDigits,
                VerificationFieldProblem::OutOfRange {
                    min: MIN_CODE_DIGITS as u64,
                    max: MAX_CODE_DIGITS as u64,
                },
            ));
        }
        if max_attempts == 0 || max_attempts > MAX_CODE_ATTEMPTS {
            return Err(invalid(
                VerificationField::CodeAttempts,
                VerificationFieldProblem::OutOfRange {
                    min: 1,
                    max: MAX_CODE_ATTEMPTS as u64,
                },
            ));
        }
        Ok(Self {
            digits,
            max_attempts,
            ttl,
        })
    }

    /// The number of digits.
    #[must_use]
    pub const fn digits(self) -> u8 {
        self.digits
    }

    /// The number of attempts.
    #[must_use]
    pub const fn max_attempts(self) -> u8 {
        self.max_attempts
    }

    /// The lifetime.
    #[must_use]
    pub const fn ttl(self) -> Lifetime {
        self.ttl
    }

    /// The same policy, its codes never expiring after `cap` ([`Lifetime::not_after`]).
    #[must_use]
    pub const fn not_after(self, cap: DateTime<Utc>) -> Self {
        Self {
            ttl: self.ttl.not_after(cap),
            ..self
        }
    }
}
