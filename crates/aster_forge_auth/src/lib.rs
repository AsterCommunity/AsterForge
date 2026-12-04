//! Product-neutral local session authentication mechanics.
//!
//! `aster_forge_auth` owns JWT token contracts, validation policy, token-pair issuance, and the
//! refresh-rotation coordinator (feature `jwt`), password-hash execution (`password`), login
//! failure backoff (`login-backoff`) and the one local-password entry point (`credentials`).
//! Product repositories own account state, database transactions, session tables, cookies,
//! permissions, audit events, and error presentation. Refresh sessions are accessed through
//! `RefreshSessionStore`, so the JWT, password, backoff and credentials code does not depend on
//! `SeaORM` or a product schema. Feature `store` adds [`AccountId`] stores: the lock-order witness
//! of auth writes (`AuthTxn`, `with_auth_transaction`) over a `SeaORM` transaction. Feature
//! `account-flows` adds `AccountPort`, the product's account table as the account flows use it;
//! feature `test-support` (test-only) adds its conformance suite, `test_support::account_port`.
//!
//! JWT support is the `jwt` feature and needs exactly one backend feature: `aws-lc-rs` (default)
//! or `rust-crypto`; each backend enables `jwt`. A consumer that needs only `password`,
//! `login-backoff` or `credentials` disables default features and compiles no JWT code and no
//! `jsonwebtoken`.
//! The product entrypoint must call `initialize_jwt_crypto_provider` before any JWT use,
//! including direct `jsonwebtoken` calls. This installs a process-wide provider, not an
//! instance-specific backend. Signing algorithms remain a runtime `JwtPolicy` choice.
//!
//! ```
//! # #[cfg(feature = "jwt")]
//! # fn main() -> aster_forge_auth::Result<()> {
//! use aster_forge_auth::{AuthTokenType, JwtKey, JwtPolicy, JwtSigner, JwtVerifier,
//!     AccountPublicId, Restriction, SessionId, SessionVersion};
//!
//! aster_forge_auth::initialize_jwt_crypto_provider()?;
//! let key = JwtKey::hmac([42; 32])?; // Product loads a dedicated random signing key.
//! let policy = JwtPolicy::new("product", "local-web", 900, 604_800)?;
//! let signer = JwtSigner::with_system_clock(key.clone(), policy.clone());
//! let verifier = JwtVerifier::with_system_clock(key, policy);
//! // The account's public id, read from the product's column; never its internal id.
//! let account = AccountPublicId::generate();
//! let pair = signer.issue(account, SessionId::new("session-1")?,
//!     SessionVersion::new(1), Restriction::None)?;
//! let verified = verifier.verify(&pair.access_token, AuthTokenType::Access)?;
//! assert_eq!(verified.claims().sub, account);
//! // Product persists the session before publishing pair, and checks current authorization.
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "jwt"))]
//! # fn main() {}
//! ```
#![deny(missing_docs)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

#[cfg(all(feature = "aws-lc-rs", feature = "rust-crypto"))]
compile_error!(
    "aster_forge_auth: features `aws-lc-rs` and `rust-crypto` are mutually exclusive; disable default features to select `rust-crypto`"
);
#[cfg(all(
    feature = "jwt",
    not(any(feature = "aws-lc-rs", feature = "rust-crypto"))
))]
compile_error!(
    "aster_forge_auth: feature `jwt` needs exactly one JWT backend feature: `aws-lc-rs` or `rust-crypto`"
);

mod account;
#[cfg(feature = "jwt")]
mod coordinator;
mod error;
#[cfg(feature = "jwt")]
mod ids;
#[cfg(feature = "jwt")]
mod jwt;
#[cfg(feature = "jwt")]
mod provider;
#[cfg(feature = "jwt")]
mod refresh;
#[cfg(feature = "test-support")]
pub mod test_support;
mod time;

#[cfg(feature = "account-flows")]
pub use account::{
    Account, AccountKey, AccountPort, AccountStatus, Created, EmailChange, EmailVerification,
    Locked, LoginAccount, NewAccount, PasswordChange,
};
pub use account::{AccountId, AccountPublicId, AccountPublicIdError, SessionVersion};
#[cfg(feature = "store")]
pub use account::{AuthTxn, Precedes, stage, with_auth_transaction};
#[cfg(feature = "jwt")]
pub use coordinator::RefreshCoordinator;
pub use error::{AuthError, Result};
#[cfg(feature = "jwt")]
pub use ids::{IdSource, RandomIdSource, RefreshJti, SessionId};
#[cfg(feature = "jwt")]
pub use jwt::{
    AuthTokenPair, AuthTokenType, JwtAlgorithm, JwtKey, JwtPolicy, JwtSigner, JwtVerifier,
    Restriction, TokenClaims, VerifiedToken,
};
#[cfg(feature = "jwt")]
pub use provider::initialize_jwt_crypto_provider;
#[cfg(feature = "jwt")]
pub use refresh::{
    ClientContext, RefreshDecision, RefreshError, RefreshOutcome, RefreshPolicy, RefreshRejection,
    RefreshRotationRequest, RefreshSession, RefreshSessionStore, RefreshStoreOutcome,
    RefreshTokenService, classify_refresh,
};
pub use time::{Clock, FixedClock, SystemClock};

#[cfg(feature = "login-backoff")]
mod login_backoff;
#[cfg(feature = "login-backoff")]
pub use login_backoff::{
    LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy,
    MAX_LOGIN_BACKOFF_DOUBLINGS, MAX_LOGIN_BACKOFF_SECONDS, MAX_LOGIN_BACKOFF_THRESHOLD,
    login_backoff_source,
};

#[cfg(feature = "password")]
mod password;
#[cfg(feature = "password")]
pub use password::{
    DEFAULT_PASSWORD_HASH_MAX_CONCURRENCY, PasswordHash, PasswordHashRuntime, PasswordWorkError,
};

#[cfg(feature = "credentials")]
mod credentials;
#[cfg(feature = "credentials")]
pub use credentials::{
    CredentialAccount, CredentialAttempt, CredentialError, CredentialLimits, CredentialOutcome,
    CredentialRejection, CredentialRejectionReason, CredentialVerifier,
    DEFAULT_MAX_IDENTIFIER_BYTES, DEFAULT_MAX_PASSWORD_BYTES, VerifiedCredential,
};
