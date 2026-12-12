//! Local passwords: password-hash execution (feature `password`), and with feature `accounts`
//! the login failure backoff, the identifiers it keys on, and the one local-password entry point
//! (`CredentialVerifier`): identifier parsing, the backoff check, the lookup, one hash (a dummy for
//! unknown accounts), then the account; and the rule new passwords meet (`PasswordPolicy`).

#[cfg(feature = "accounts")]
mod identifier;
#[cfg(feature = "accounts")]
mod login_backoff;
#[cfg(feature = "password")]
mod password;
#[cfg(feature = "accounts")]
mod policy;
#[cfg(feature = "accounts")]
mod verifier;

#[cfg(feature = "accounts")]
pub use identifier::{CredentialIdentifier, ExactIdentifier, MAX_EXACT_IDENTIFIER_BYTES};
#[cfg(feature = "accounts")]
pub use login_backoff::{
    AttemptBucket, DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY, DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
    DEFAULT_LOGIN_BACKOFF_THRESHOLD, DEFAULT_LOGIN_BACKOFF_WINDOW, LoginBackoff,
    LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy, MAX_LOGIN_BACKOFF_DOUBLINGS,
};
#[cfg(feature = "password")]
pub use password::{
    DEFAULT_PASSWORD_HASH_MAX_CONCURRENCY, PasswordHash, PasswordHashRuntime, PasswordWorkError,
};
#[cfg(feature = "accounts")]
pub use policy::{PasswordPolicy, PasswordRejected, PasswordRuleViolation};
#[cfg(feature = "accounts")]
pub use verifier::NewPasswordError;
#[cfg(feature = "accounts")]
pub use verifier::NewPasswordHash;
#[cfg(feature = "accounts")]
pub use verifier::{
    CredentialAccount, CredentialAttempt, CredentialError, CredentialOutcome, CredentialRejection,
    CredentialRejectionReason, CredentialVerifier, DEFAULT_MAX_IDENTIFIER_BYTES,
    DEFAULT_MAX_PASSWORD_BYTES, IdentifierParser, VerifiedCredential,
};
#[cfg(feature = "accounts")]
pub use verifier::{Admission, Admitted, LoginStore};

#[cfg(feature = "accounts")]
pub use crate::shared::setting::{
    BackoffSeconds, BackoffSecondsBounds, BackoffThreshold, BackoffThresholdBounds,
};
#[cfg(feature = "accounts")]
pub use crate::shared::setting::{InputBytes, InputBytesBounds};
#[cfg(feature = "password")]
pub use crate::shared::setting::{PasswordHashConcurrency, PasswordHashConcurrencyBounds};
