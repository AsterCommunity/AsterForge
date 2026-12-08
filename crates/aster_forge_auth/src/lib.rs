//! Product-neutral local session authentication mechanics.
//!
//! `aster_forge_auth` owns JWT token contracts, validation policy, token-pair issuance, and the
//! refresh-rotation coordinator (feature `jwt`), password-hash execution (`password`), login
//! failure backoff (`login-backoff`) and the one local-password entry point (`credentials`).
//! Product repositories own account state, database transactions, session tables, cookies,
//! permissions, audit events, and error presentation. Refresh sessions are accessed through
//! `RefreshSessionStore`, so the JWT, password, backoff and credentials code does not depend on
//! `SeaORM` or a product schema. Feature `store` adds [`AccountId`] stores: the lock-order witness
//! of auth writes (`AuthTxn`, `AuthConnection`) over a `SeaORM` transaction. Feature `accounts`
//! adds the account table and its store, `accounts::AccountStore`. Feature
//! `migrations` adds the Forge migration sets of the enabled capabilities and
//! `migrations::CanonicalColumns`, the one-time rewrite of stored usernames and email
//! addresses to their canonical form that products run from their own migration.
//!
//! The default `jwt` feature signs and verifies compact JWTs with Forge HMAC. The runtime
//! `JwtDomain` selects HS256, HS384, or HS512. Password, login backoff, and credentials can be
//! used separately with default features disabled.
//!
//! A duration or a count these APIs take from product configuration is a [`Bounded`] setting with
//! its range in its type (`TokenLifetime`, `PasswordHashConcurrency`, ...): a constant out of range
//! does not compile, and a configured value is refused where it is parsed, with a
//! [`SettingError`].
//!
//! ```
//! # #[cfg(feature = "jwt")]
//! # fn main() -> aster_forge_auth::Result<()> {
//! use std::sync::Arc;
//! use aster_forge_auth::{AccountPublicId, AuthTokenType, JwtDomain, JwtKey, JwtLeeway, JwtSigner,
//!     JwtVerifier, RandomIdSource, Restriction, SessionId, SessionVersion, TokenLifetime,
//!     TokenLifetimes};
//! use aster_forge_utils::time::{SystemClock, TimeSource};
//!
//! // The process's one time source, built once at startup: the same `Arc` goes to
//! // `aster_forge_db::clock::Clock::new` and to every type that reads time (#443).
//! let source: Arc<dyn TimeSource> = Arc::new(SystemClock);
//! let key = JwtKey::hmac([42; 32])?; // Product loads a dedicated random signing key.
//! let domain = JwtDomain::new("product", "local-web")?;
//! let signer = JwtSigner::new(key.clone(), domain.clone(), source.clone(), Arc::new(RandomIdSource));
//! let verifier = JwtVerifier::new(key, domain, JwtLeeway::secs::<0>(), source);
//! // The account's public id, read from the product's column; never its internal id.
//! let account = AccountPublicId::generate();
//! // Chosen for each issuance; a product reads them from its live configuration.
//! let lifetimes = TokenLifetimes {
//!     access: TokenLifetime::secs::<900>(),
//!     refresh: TokenLifetime::secs::<604_800>(),
//! };
//! let pair = signer.issue(account, SessionId::new("session-1")?,
//!     SessionVersion::new(1), Restriction::None, lifetimes)?;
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

mod account;
#[cfg(feature = "jwt")]
mod coordinator;
mod error;
#[cfg(feature = "jwt")]
mod ids;
#[cfg(feature = "jwt")]
mod jwt;
#[cfg(feature = "jwt")]
mod refresh;
mod setting;
#[cfg(any(feature = "jwt", feature = "login-backoff"))]
mod time;

pub use account::{AccountId, AccountPublicId, AccountPublicIdError, SessionVersion};
#[cfg(feature = "store")]
pub use account::{AuthConnection, AuthTxn, Precedes, stage};
#[cfg(feature = "jwt")]
pub use coordinator::RefreshCoordinator;
pub use error::{AuthError, Result};
#[cfg(feature = "jwt")]
pub use ids::{IdSource, RandomIdSource, RefreshJti, SessionId};
#[cfg(feature = "jwt")]
pub use jwt::{
    AuthTokenPair, AuthTokenType, JwtAlgorithm, JwtDomain, JwtKey, JwtSigner, JwtVerifier,
    Restriction, TokenClaims, TokenLifetimes, VerifiedToken,
};
#[cfg(feature = "jwt")]
pub use refresh::{
    ClientContext, RefreshDecision, RefreshError, RefreshOutcome, RefreshPolicy, RefreshRejection,
    RefreshRotationRequest, RefreshSession, RefreshSessionStore, RefreshStoreOutcome,
    RefreshTokenService, classify_refresh,
};
pub use setting::{
    AuthSetting, Bounded, BoundedSetting, CountSetting, DurationSetting, SettingError,
    SettingProblem,
};
#[cfg(feature = "login-backoff")]
pub use setting::{BackoffSeconds, BackoffSecondsBounds, BackoffThreshold, BackoffThresholdBounds};
#[cfg(feature = "credentials")]
pub use setting::{InputBytes, InputBytesBounds};
#[cfg(feature = "jwt")]
pub use setting::{
    JwtLeeway, JwtLeewayBounds, RefreshConcurrency, RefreshConcurrencyBounds, ReuseWindow,
    ReuseWindowBounds, TokenBytes, TokenBytesBounds, TokenLifetime, TokenLifetimeBounds,
};
#[cfg(feature = "password")]
pub use setting::{PasswordHashConcurrency, PasswordHashConcurrencyBounds};

#[cfg(feature = "accounts")]
pub mod accounts;
#[cfg(feature = "accounts")]
pub use accounts::ACCOUNTS_DOMAIN;

#[cfg(feature = "migrations")]
pub mod migrations;

#[cfg(feature = "mfa")]
pub mod mfa;
#[cfg(feature = "mfa")]
pub use mfa::MFA_DOMAIN;

#[cfg(feature = "verification")]
pub mod verification;
#[cfg(feature = "verification")]
pub use verification::DOMAIN;

#[cfg(feature = "login-backoff")]
mod identifier;
#[cfg(feature = "login-backoff")]
pub use identifier::{CredentialIdentifier, ExactIdentifier, MAX_EXACT_IDENTIFIER_BYTES};
#[cfg(feature = "login-backoff")]
mod login_backoff;
#[cfg(feature = "login-backoff")]
pub use login_backoff::{
    LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy,
    MAX_LOGIN_BACKOFF_DOUBLINGS, login_backoff_source,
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
    DEFAULT_MAX_IDENTIFIER_BYTES, DEFAULT_MAX_PASSWORD_BYTES, IdentifierParser, VerifiedCredential,
};
