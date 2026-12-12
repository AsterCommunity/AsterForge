//! One-time verification tokens and the mail allowances between sends (feature `accounts`), in
//! Forge-owned tables: the links and codes of the account flows (activation, password reset,
//! email change, email codes, invitations) and of external sign-in's mail step.
//!
//! - The token table `aster_forge_auth_verification_tokens` (domain [`VERIFICATION_DOMAIN`],
//!   `com.astercosm.forge.auth`) holds one link or code per purpose and subject: issuing again
//!   supersedes, a live link is mailed again rather than replaced, and a link or code is consumed
//!   once. Secrets are stored only as hashes; a link's secret is derived under the link key
//!   ([`TokenKeys`]), so only the key's holder can mail it again. Its store is crate-private: the
//!   flows issue, mail and consume every token, and a product sets only their policy
//!   ([`Lifetime`], [`TokenTtl`], and with feature `mfa` the codes' `CodePolicy`) and keys.
//! - [`CooldownStore`] owns `aster_forge_auth_verification_cooldowns` (same domain): how often
//!   something is sent per purpose and [`CooldownSubject`] (an address, an account, a flow, or
//!   a requester and an address), as an [`Allowance`] of windows (`count` per `period`) whose
//!   takes are stored slots. A take is all or nothing across windows and subjects, never
//!   extends a wait, and commits or rolls back with the send's transaction. Subjects are stored
//!   only as keyed digests ([`CooldownKey`]).
//! - The stores read the clock set on the `ForgeReady` they were connected from, only after the
//!   row lock (`aster_forge_db::clock::Clock`, #286).
//! - Every write runs in the caller's transaction through an [`AuthTxn`](crate::AuthTxn) at
//!   the [`Cooldown`](crate::stage::Cooldown) or [`Token`](crate::stage::Token) stage of the
//!   lock order, in a transaction of an [`AuthConnection`](crate::AuthConnection), so the
//!   product's own writes and the token's commit or roll back together. An account subject is
//!   built only from a transaction that holds the account ([`VerificationSubject::account_of`]),
//!   which only the account store's locks give (feature `accounts`, which this module is part of).
//! - Deleting an account deletes both its tokens and its allowance slots in the deleting
//!   transaction (the account flows' deletion): a later account with the same id would inherit
//!   what is left.
//! - `migrations()` (with feature `migrations`) is the auth domain's migration set (both
//!   tables); connecting a store without it fails at startup naming the table.

mod cleanup;
mod cooldown;
mod error;
pub(crate) mod expiry;
#[cfg(feature = "migrations")]
mod migrations;
mod policy;
mod secret;
pub(crate) mod store;
mod subject;

#[cfg(feature = "mfa")]
pub use crate::shared::setting::{CodeAttempts, CodeAttemptsBounds, CodeDigits, CodeDigitsBounds};
pub use crate::shared::setting::{TokenTtl, TokenTtlBounds};
#[cfg(feature = "test-support")]
pub use cooldown::AllowanceSlotSnapshot;
pub use cooldown::{
    Allowance, AllowanceCount, AllowanceCountBounds, AllowanceDecision, AllowanceWindow,
    COOLDOWN_KEY_LABEL, CooldownField, CooldownKey, CooldownPeriod, CooldownPeriodBounds,
    CooldownStore, CooldownStoreError, CooldownSubject, MAX_ALLOWANCE_WINDOWS,
};
pub use error::{VerificationField, VerificationFieldProblem, VerificationStoreError};
// The expired-row cleanup the account flows' upkeep runs; tests pass their own budget.
#[cfg(feature = "test-support")]
pub use expiry::ExpiredRows;
#[cfg(feature = "migrations")]
pub use migrations::migrations;
#[cfg(feature = "mfa")]
pub use policy::CodePolicy;
pub use policy::Lifetime;
#[cfg(feature = "mfa")]
pub use secret::CODE_HASH_KEY_LABEL;
pub(crate) use secret::LinkSecret;
pub use secret::{LINK_KEY_LABEL, TokenKeys};
#[cfg(feature = "mfa")]
pub(crate) use store::CodeVerdict;
pub use store::VERIFICATION_DOMAIN;
pub(crate) use store::{FoundLink, LinkPlan, Mailing, VerificationTokenStore};
pub use subject::{
    MAX_SUBJECT_BYTES, MAX_TARGET_BYTES, VerificationPurpose, VerificationSubject,
    VerificationTarget,
};

#[cfg(test)]
mod tests;
