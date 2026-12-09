//! Product-neutral local session authentication mechanics.
//!
//! `aster_forge_auth` owns JWT token contracts and their validation (feature `jwt`),
//! password-hash execution (`password`), login failure backoff (`login-backoff`) and the one
//! local-password entry point (`credentials`). Feature `store` adds [`AccountId`] stores: the
//! lock-order witness of auth writes (`AuthTxn`, `AuthConnection`) over a `SeaORM` transaction.
//! Feature `accounts` adds the account and session tables and their stores
//! (`accounts::AccountStore`, `accounts::Sessions`): only the session store signs tokens, each from
//! a session row it wrote, and refreshes, revokes and lists them. Feature `migrations` adds the
//! Forge migration sets of the enabled capabilities and, with `accounts`, `accounts::import`, the
//! one-time move of a product's users into the account table. Products own permissions, cookies,
//! audit events, error presentation and their per-session extras, keyed by the session's `sid`.
//!
//! The `jwt` feature verifies compact JWTs with Forge HMAC; a stateless verifier (a gateway, a
//! WebSocket server) needs nothing else. The runtime `JwtDomain` selects HS256, HS384, or HS512.
//! Password, login backoff, and credentials can be used separately with default features
//! disabled.
//!
//! A duration or a count these APIs take from product configuration is an
//! [`aster_forge_utils::setting::Bounded`] value with its range in its type (`TokenLifetime`,
//! `PasswordHashConcurrency`, ...): a constant out of range does not compile, and a configured
//! value is refused where it is parsed, with an `aster_forge_utils::setting::SettingError`.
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
mod error;
#[cfg(feature = "jwt")]
mod ids;
#[cfg(feature = "jwt")]
mod jwt;
mod setting;
#[cfg(any(feature = "jwt", feature = "login-backoff"))]
mod time;

#[cfg(feature = "store")]
pub use account::{
    ACCOUNT_PROFILES_TABLE, ACCOUNTS_DOMAIN, ACCOUNTS_TABLE, AuthConnection, AuthTxn,
    PENDING_SIGN_INS_TABLE, Precedes, SESSIONS_TABLE, stage,
};
pub use account::{AccountId, AccountPublicId, AccountPublicIdError, SessionVersion};
pub use error::{AuthError, Result};
#[cfg(feature = "accounts")]
pub use ids::{IdSource, RandomIdSource};
#[cfg(feature = "jwt")]
pub use ids::{RefreshJti, SessionId};
#[cfg(feature = "accounts")]
pub use jwt::JwtSigner;
#[cfg(feature = "jwt")]
pub use jwt::{
    AuthTokenPair, AuthTokenType, JwtAlgorithm, JwtDomain, JwtKey, JwtVerifier, Restriction,
    TokenClaims, TokenLifetimes, VerifiedToken,
};
#[cfg(feature = "login-backoff")]
pub use setting::{BackoffSeconds, BackoffSecondsBounds, BackoffThreshold, BackoffThresholdBounds};
#[cfg(feature = "accounts")]
pub use setting::{BearerSessions, BearerSessionsBounds};
#[cfg(feature = "credentials")]
pub use setting::{InputBytes, InputBytesBounds};
#[cfg(feature = "jwt")]
pub use setting::{
    JwtLeeway, JwtLeewayBounds, TokenBytes, TokenBytesBounds, TokenLifetime, TokenLifetimeBounds,
};
#[cfg(feature = "password")]
pub use setting::{PasswordHashConcurrency, PasswordHashConcurrencyBounds};

#[cfg(feature = "accounts")]
pub mod accounts;

#[cfg(feature = "mfa")]
pub mod mfa;
#[cfg(feature = "mfa")]
pub use mfa::MFA_DOMAIN;

#[cfg(feature = "account-flows")]
pub mod flows;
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
