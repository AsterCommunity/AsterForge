//! Product-neutral local session authentication mechanics, one public module per domain. No
//! feature is on by default: a consumer names what it uses, by the combinations products choose
//! (#692): `password` (hashing only), `accounts` (the account kernel), with `mfa`, `external` and
//! `invitations`, and `migrations` for the component that migrates.
//!
//! - At the root, what every domain uses: the identifiers ([`AccountId`], [`AccountPublicId`],
//!   [`SessionVersion`], ...), [`AuthError`], and with `accounts` the lock-order witness of auth
//!   writes (`AuthTxn`, `AuthConnection`, `stage`) and the table names.
//! - `credentials` (features `password` and `accounts`): password-hash execution
//!   (`PasswordHashRuntime`, all a consumer that only hashes needs), the login failure backoff and
//!   the one local-password entry point (`CredentialVerifier`).
//! - `tokens` (feature `accounts`): JWT token contracts and their validation with Forge HMAC.
//!   The runtime `JwtDomain` selects HS256, HS384, or HS512.
//! - `accounts` (feature `accounts`): the account table and its store, the first lock of every
//!   auth write; with `migrations`, its migration set and `accounts::import`, the one-time move of
//!   a product's users into the account table.
//! - `sessions` and `sign_in` (feature `accounts`): sessions in a Forge-owned table, which only
//!   the session store signs, refreshes, revokes and lists, and the sign-in between its first and
//!   second factor.
//! - `verification` and `flows` (feature `accounts`): one-time verification tokens and their
//!   cooldowns, and the account flows that mail a link (invitations with `invitations`).
//! - `mfa` (feature `mfa`): second factors.
//! - `external` (feature `external`): external sign-in over `aster_forge_external_auth`'s
//!   provider drivers, and the tables it keeps.
//!
//! Feature `migrations` adds the Forge migration sets of the enabled domains. Products own
//! permissions, cookies, audit events, error presentation and their per-session extras, keyed by
//! the session's `sid`.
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

#[cfg(feature = "accounts")]
pub use shared::{
    ACCOUNT_PROFILES_TABLE, ACCOUNTS_TABLE, AuthConnection, AuthTxn, PENDING_SIGN_INS_TABLE,
    Precedes, SESSIONS_TABLE, stage,
};
pub use shared::{
    AccountId, AccountPublicId, AccountPublicIdError, AuthError, Result, SessionVersion,
};
#[cfg(feature = "accounts")]
pub use shared::{RefreshJti, SessionId};

#[cfg(feature = "password")]
pub mod credentials;
#[cfg(feature = "accounts")]
pub mod tokens;

#[cfg(feature = "accounts")]
pub mod accounts;
#[cfg(feature = "accounts")]
pub mod browser;
#[cfg(feature = "accounts")]
pub mod cookies;
#[cfg(feature = "accounts")]
pub mod sessions;
#[cfg(feature = "accounts")]
pub mod sign_in;

#[cfg(feature = "mfa")]
pub mod mfa;

#[cfg(feature = "accounts")]
pub mod verification;

#[cfg(feature = "accounts")]
pub mod flows;

#[cfg(feature = "external")]
pub mod external;

#[cfg(feature = "captcha")]
pub mod captcha;

/// Test support shared by the crate's database tests (the backends, the migrated stores, seeded
/// accounts, hand-set clocks).
#[cfg(all(test, feature = "accounts", feature = "migrations"))]
mod testing;
