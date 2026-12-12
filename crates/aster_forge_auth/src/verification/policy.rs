//! How long a token lives ([`Lifetime`]) and how a code is shaped ([`CodePolicy`]).

use chrono::{DateTime, Utc};

use crate::shared::setting::{CodeAttempts, CodeDigits, TokenTtl};

/// How long a token is valid after the store issues it ([`TokenTtl`]), and optionally the
/// latest expiry the caller allows ([`Self::not_after`]). The store reads its clock after its
/// lock and stores microseconds: a token issued at `now` expires at `min(now + ttl, not_after)`
/// (`not_after` truncated to microseconds), so it is live through the microsecond before that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lifetime {
    ttl: TokenTtl,
    not_after: Option<DateTime<Utc>>,
}

impl Lifetime {
    /// A lifetime of `ttl`.
    #[must_use]
    pub const fn new(ttl: TokenTtl) -> Self {
        Self {
            ttl,
            not_after: None,
        }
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

    /// The time to live.
    #[must_use]
    pub const fn ttl(self) -> TokenTtl {
        self.ttl
    }

    /// The latest expiry, if capped.
    #[must_use]
    pub const fn cap(self) -> Option<DateTime<Utc>> {
        self.not_after
    }
}

/// The shape of an issued code: its [`CodeDigits`], its [`CodeAttempts`] and its [`Lifetime`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodePolicy {
    digits: CodeDigits,
    max_attempts: CodeAttempts,
    lifetime: Lifetime,
}

impl CodePolicy {
    /// A policy of `digits` digits and `max_attempts` attempts, valid for `lifetime`.
    #[must_use]
    pub const fn new(digits: CodeDigits, max_attempts: CodeAttempts, lifetime: Lifetime) -> Self {
        Self {
            digits,
            max_attempts,
            lifetime,
        }
    }

    /// The number of digits.
    #[must_use]
    pub const fn digits(self) -> CodeDigits {
        self.digits
    }

    /// The number of attempts.
    #[must_use]
    pub const fn max_attempts(self) -> CodeAttempts {
        self.max_attempts
    }

    /// The codes' lifetime.
    #[must_use]
    pub const fn lifetime(self) -> Lifetime {
        self.lifetime
    }
}
