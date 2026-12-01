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
mod ports;

pub use contact::{
    ACTIVATION, AccountFlowPolicy, AccountFlows, DeferredRequest, EMAIL_CHANGE, EMAIL_CODE,
    EmailChangeConfirmation, EmailChangeOutcome, PASSWORD_RESET,
};
pub use error::{FlowError, InvalidEmail, InvalidPolicy};
pub use ports::{AccountMail, AccountPorts, AccountSnapshot, EmailChangeApplied};
