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

mod shared;

#[cfg(any(feature = "password", feature = "login-backoff"))]
mod credentials;
#[cfg(feature = "jwt")]
mod tokens;

#[cfg(feature = "accounts")]
pub mod accounts;
#[cfg(feature = "accounts")]
pub mod sessions;
#[cfg(feature = "accounts")]
pub mod sign_in;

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

#[cfg(feature = "accounts")]
pub use accounts::ACCOUNTS_DOMAIN;
#[cfg(feature = "login-backoff")]
pub use shared::setting::{
    BackoffSeconds, BackoffSecondsBounds, BackoffThreshold, BackoffThresholdBounds,
};
#[cfg(feature = "accounts")]
pub use shared::setting::{BearerSessions, BearerSessionsBounds};
#[cfg(feature = "credentials")]
pub use shared::setting::{InputBytes, InputBytesBounds};
#[cfg(feature = "jwt")]
pub use shared::setting::{
    JwtLeeway, JwtLeewayBounds, TokenBytes, TokenBytesBounds, TokenLifetime, TokenLifetimeBounds,
};
#[cfg(feature = "password")]
pub use shared::setting::{PasswordHashConcurrency, PasswordHashConcurrencyBounds};
#[cfg(feature = "store")]
pub use shared::{
    ACCOUNT_PROFILES_TABLE, ACCOUNTS_TABLE, AuthConnection, AuthTxn, PENDING_SIGN_INS_TABLE,
    Precedes, SESSIONS_TABLE, stage,
};
pub use shared::{AccountId, AccountPublicId, AccountPublicIdError, SessionVersion};
pub use shared::{AuthError, Result};
#[cfg(feature = "jwt")]
pub use shared::{RefreshJti, SessionId};
#[cfg(feature = "jwt")]
pub use tokens::{
    AuthTokenPair, AuthTokenType, JwtAlgorithm, JwtDomain, JwtKey, JwtVerifier, Restriction,
    TokenClaims, TokenLifetimes, VerifiedToken,
};
#[cfg(feature = "accounts")]
pub use tokens::{IdSource, JwtSigner, RandomIdSource};

#[cfg(feature = "credentials")]
pub use credentials::{
    CredentialAccount, CredentialAttempt, CredentialError, CredentialLimits, CredentialOutcome,
    CredentialRejection, CredentialRejectionReason, CredentialVerifier,
    DEFAULT_MAX_IDENTIFIER_BYTES, DEFAULT_MAX_PASSWORD_BYTES, IdentifierParser, VerifiedCredential,
};
#[cfg(feature = "login-backoff")]
pub use credentials::{
    CredentialIdentifier, ExactIdentifier, LoginBackoff, LoginBackoffDecision, LoginBackoffKey,
    LoginBackoffPolicy, MAX_EXACT_IDENTIFIER_BYTES, MAX_LOGIN_BACKOFF_DOUBLINGS,
    login_backoff_source,
};
#[cfg(feature = "password")]
pub use credentials::{
    DEFAULT_PASSWORD_HASH_MAX_CONCURRENCY, PasswordHash, PasswordHashRuntime, PasswordWorkError,
};
