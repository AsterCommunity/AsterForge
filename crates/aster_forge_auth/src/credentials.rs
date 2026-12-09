//! Local passwords: password-hash execution (feature `password`), login failure backoff and the
//! identifiers it keys on (`login-backoff`), and the one local-password entry point
//! ([`CredentialVerifier`], `credentials`): identifier parsing, the backoff check, the lookup, one
//! hash (a dummy for unknown accounts), then the account.

#[cfg(feature = "login-backoff")]
mod identifier;
#[cfg(feature = "login-backoff")]
mod login_backoff;
#[cfg(feature = "password")]
mod password;
#[cfg(feature = "credentials")]
mod verifier;

#[cfg(feature = "login-backoff")]
pub use identifier::{CredentialIdentifier, ExactIdentifier, MAX_EXACT_IDENTIFIER_BYTES};
#[cfg(feature = "login-backoff")]
pub use login_backoff::{
    LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy,
    MAX_LOGIN_BACKOFF_DOUBLINGS, login_backoff_source,
};
#[cfg(feature = "password")]
pub use password::{
    DEFAULT_PASSWORD_HASH_MAX_CONCURRENCY, PasswordHash, PasswordHashRuntime, PasswordWorkError,
};
#[cfg(feature = "credentials")]
pub use verifier::{
    CredentialAccount, CredentialAttempt, CredentialError, CredentialLimits, CredentialOutcome,
    CredentialRejection, CredentialRejectionReason, CredentialVerifier,
    DEFAULT_MAX_IDENTIFIER_BYTES, DEFAULT_MAX_PASSWORD_BYTES, IdentifierParser, VerifiedCredential,
};

#[cfg(feature = "login-backoff")]
pub use crate::shared::setting::{
    BackoffSeconds, BackoffSecondsBounds, BackoffThreshold, BackoffThresholdBounds,
};
#[cfg(feature = "credentials")]
pub use crate::shared::setting::{InputBytes, InputBytesBounds};
#[cfg(feature = "password")]
pub use crate::shared::setting::{PasswordHashConcurrency, PasswordHashConcurrencyBounds};
