//! Account flow kernels on top of Forge's auth primitives.
//!
//! `aster_forge_auth` holds the primitives (login backoff, credential
//! verification, MFA) and stays free of database code; `aster_forge_db`
//! holds the verification-token and cooldown store. This crate composes them
//! into the account flows both products implement identically, owning the
//! ordering, uniform responses, deferral, cooldowns, tokens and the email
//! ownership rule, while the product supplies its accounts and mail through
//! [`AccountPorts`]:
//!
//! - [`AccountFlows`]: registration activation, password reset, email change
//!   and email sign-in codes (contact verification and account recovery).
//! - [`ExternalAccountFlows`]: external sign-in on top of the
//!   `aster_forge_external_auth` provider drivers: the browser-bound flow,
//!   identity resolution, email verification, password link and pending
//!   links that complete only inside the account's full authentication.
//!
//! Products keep routes, cookies, templates and branding, the account entity
//! and its state policy, sessions, audit events, and which flows are enabled.
//!
//! Select exactly one JWT backend for `aster_forge_auth`, `aws-lc-rs`
//! (default) or `rust-crypto`, through this crate's features.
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

mod contact;
mod error;
mod external;
mod ports;

pub use aster_forge_validation::email::NormalizedEmail;
pub use aster_forge_validation::login::LoginIdentifier;
pub use aster_forge_validation::username::{Username, UsernamePolicy};
pub use contact::{
    AccountFlowPolicy, AccountFlows, DeferredRequest, EmailChangeConfirmation, EmailChangeOutcome,
};
pub use error::FlowError;
pub use external::{
    AccountProvisioning, AllowedDomains, BrowserSecret, CredentialRecord, EmailRequirement,
    ExternalAccountFlows, ExternalAccountPorts, ExternalFlowPolicy, ExternalProviderPolicy,
    ExternalRejection, ExternalSignIn, LinkedIdentity, LoginCallback, LoginStarted, PasswordLink,
    PendingLink, ProviderStatus, ProvisionRequest, VerifiedEmailLinking,
};
pub use ports::{AccountMail, AccountPorts, AccountSnapshot, AccountStatus, EmailChangeApplied};

/// The wall clock the flows read; injectable for tests.
type WallClock = std::sync::Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>;
