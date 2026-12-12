//! Local passwords: password-hash execution (feature `password`), and with feature `credentials`
//! the login failure backoff, the identifiers it keys on, and the one local-password entry point
//! (`CredentialVerifier`): identifier parsing, the backoff check, the lookup, one hash (a dummy for
//! unknown accounts), then the account; and the rule new passwords meet (`PasswordPolicy`).

#[cfg(feature = "credentials")]
mod identifier;
#[cfg(feature = "credentials")]
mod login_backoff;
#[cfg(feature = "password")]
mod password;
#[cfg(feature = "credentials")]
mod password_policy;
#[cfg(feature = "credentials")]
mod verifier;

#[cfg(feature = "credentials")]
pub use identifier::{CredentialIdentifier, ExactIdentifier, MAX_EXACT_IDENTIFIER_BYTES};
#[cfg(feature = "credentials")]
pub use login_backoff::{
    AttemptBucket, DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY, DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
    DEFAULT_LOGIN_BACKOFF_THRESHOLD, DEFAULT_LOGIN_BACKOFF_WINDOW, LoginBackoff,
    LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy, MAX_LOGIN_BACKOFF_DOUBLINGS,
};
#[cfg(feature = "password")]
pub use password::{
    DEFAULT_PASSWORD_HASH_MAX_CONCURRENCY, PasswordHash, PasswordHashRuntime, PasswordWorkError,
};
#[cfg(feature = "credentials")]
pub use password_policy::{PasswordPolicy, PasswordRejected, PasswordRuleViolation};
#[cfg(feature = "flows")]
pub use verifier::NewPasswordError;
#[cfg(feature = "accounts")]
pub use verifier::NewPasswordHash;
#[cfg(feature = "credentials")]
pub use verifier::{
    CredentialAccount, CredentialAttempt, CredentialError, CredentialOutcome, CredentialRejection,
    CredentialRejectionReason, CredentialVerifier, DEFAULT_MAX_IDENTIFIER_BYTES,
    DEFAULT_MAX_PASSWORD_BYTES, IdentifierParser, VerifiedCredential,
};

#[cfg(feature = "credentials")]
pub use crate::shared::setting::{
    BackoffSeconds, BackoffSecondsBounds, BackoffThreshold, BackoffThresholdBounds,
};
#[cfg(feature = "credentials")]
pub use crate::shared::setting::{InputBytes, InputBytesBounds};
#[cfg(feature = "password")]
pub use crate::shared::setting::{PasswordHashConcurrency, PasswordHashConcurrencyBounds};
