//! Second factors (feature `mfa`): TOTP and recovery codes in Forge-owned tables, behind a
//! per-account attempt budget.
//!
//! - [`MfaStore`] owns `aster_forge_auth_totp_factors` and `aster_forge_auth_recovery_codes`
//!   (domain [`MFA_DOMAIN`], `com.astercosm.forge.auth.mfa`). It stages, confirms and verifies
//!   TOTP secrets, replaces and consumes recovery codes, and removes an account's factors. Every
//!   write runs in the product's transaction through an [`AuthTxn`](crate::AuthTxn) at the
//!   [`Mfa`](crate::stage::Mfa) stage of the lock order, in a transaction of an
//!   [`AuthConnection`](crate::AuthConnection): its writes commit or roll back with the
//!   callback's result.
//! - [`SecondFactorBudget`] is the attempt budget, one GCRA tier per account on the cache's
//!   `GcraLimiter`: every check spends one attempt before any other work.
//! - `migrations()` (with feature `migrations`) is the MFA domain's migration set. A product
//!   that uses MFA extends it, together with the accounts set its tables reference (it is refused
//!   otherwise); one that does not extends nothing and gets no MFA table, and connecting the
//!   store without it fails at startup naming the missing tables. Every MFA write takes the
//!   account an `accounts::AccountStore` lock holds (feature `accounts`, which `mfa` implies).
//!
//! The product keeps the HTTP flows (enrolment, login challenge), their flow tokens, the UI,
//! its audit events, and which accounts must use MFA.
//!
//! ```ignore
//! // Startup.
//! let forge = ForgeMigrations::new()
//!     .extend(aster_forge_auth::accounts::migrations())
//!     .extend(aster_forge_auth::mfa::migrations());
//! let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
//! let accounts = AccountStore::connect_with(&ready, RegistrationWindow::secs::<86400>())?;
//! let store = MfaStore::connect_with(&ready, MfaSecretKeys::new(master_key))?;
//! // `source`: the process's one `Arc<dyn TimeSource>`, the one `Clock::new` wraps (#443).
//! let limiter = GcraLimiter::new(cache, config.rate_limit.redis_eviction, source.clone()).await?;
//! let login_budget = SecondFactorBudget::new(
//!     limiter,
//!     config.rate_limit.second_factor,
//!     ReverseDns::new("com.example.product.mfa-login"),
//!     // Recommended: while Redis is down, degrade to per-instance budgets (`Refuse` would stop
//!     // every second factor until Redis is back).
//!     GcraFallback::Local,
//! );
//!
//! // Login, second step, in one auth transaction: the account is locked first, then the
//! // product's login flow, then the MFA check runs.
//! let outcome = with_transaction(&AuthConnection::new(&db), async |auth| {
//!     let AccountLock::Held(held) = accounts.lock(auth, account).await? else {
//!         return Ok(SecondFactorOutcome::Rejected);
//!     };
//!     let flow = held.advance::<Flow>();
//!     lock_login_flow(&flow.auth().transaction(), &flow_token).await?; // the product's flow row
//!     let mfa = flow.advance::<Mfa>();
//!     let outcome = store.verify_totp_in(mfa.auth(), &login_budget, &code).await?;
//!     if outcome == SecondFactorOutcome::Accepted {
//!         consume_login_flow(&mfa.auth().transaction(), &flow_token).await?;
//!     }
//!     Ok(outcome)
//! })
//! .await?;
//! match outcome {
//!     SecondFactorOutcome::Accepted => { /* issue the session */ }
//!     SecondFactorOutcome::Rejected => { /* answer 401 */ }
//!     SecondFactorOutcome::Limited { retry_after } => { /* answer 429 */ }
//! }
//! // `verify_totp_in` takes the budget attempt in the cache before any MFA store operation (the
//! // product's account and flow locks above come first). The attempt is not part of the
//! // transaction: a rollback restores the code or step, never the attempt.
//! ```

mod budget;
#[cfg(feature = "migrations")]
mod import;
#[cfg(feature = "migrations")]
mod migrations;
mod recovery;
mod store;
mod totp;

pub use crate::shared::setting::{RecoveryCodeCount, RecoveryCodeCountBounds};
pub use budget::{SecondFactorBudget, SecondFactorBudgetError};
#[cfg(feature = "migrations")]
pub use import::{
    ImportedTotp, TotpImport, TotpImportError, TotpImportOutcome, TotpImportProblem,
    TotpImportReport, TotpImportSecret, TotpRefusal,
};
#[cfg(feature = "migrations")]
pub use migrations::migrations;
pub use recovery::{DEFAULT_RECOVERY_CODES, RECOVERY_CODE_CHARS, RecoveryCodes};
pub use store::{
    MAX_TOTP_LABEL_BYTES, MFA_DOMAIN, MfaField, MfaFieldProblem, MfaRemoval, MfaSecretKeys,
    MfaStatus, MfaStore, MfaStoreError, SecondFactorOutcome, TOTP_ENROLLMENT_TTL, TotpEnrollment,
};
pub(crate) use store::{Result, lock_factor};
pub use totp::{
    MAX_TOTP_SECRET_BYTES, MIN_TOTP_SECRET_BYTES, TOTP_DIGITS, TOTP_SECRET_BYTES, TOTP_SKEW_STEPS,
    TOTP_STEP_SECONDS, TotpStep,
};

#[cfg(test)]
mod tests;
