//! Second factors (feature `mfa`): TOTP and recovery codes in Forge-owned tables, behind a
//! per-account attempt budget.
//!
//! - [`MfaStore`] owns `aster_forge_auth_totp_factors` and `aster_forge_auth_recovery_codes`
//!   (domain [`MFA_DOMAIN`], `com.astercosm.forge.auth.mfa`). It stages, confirms and verifies
//!   TOTP secrets, replaces and consumes recovery codes, and removes an account's factors. Every
//!   write runs in the product's transaction (an [`AuthConnection`](crate::AuthConnection)'s),
//!   on the account's lock as the product holds it: Forge moves to its own stage of the lock
//!   order itself (#704), and its writes commit or roll back with the callback's result.
//! - [`SecondFactorBudget`] is the attempt budget, one GCRA tier per account on the cache's
//!   `GcraLimiter`: every check spends one attempt before any other work.
//! - `migrations()` (with feature `migrations`) is the MFA domain's migration set. A product
//!   that uses MFA extends it, together with the accounts set its tables reference (it is refused
//!   otherwise); one that does not extends nothing and gets no MFA table, and connecting the
//!   store without it fails at startup naming the missing tables. Every MFA write takes the
//!   account an `accounts::AccountStore` lock holds (feature `accounts`, which `mfa` implies).
//!
//! The product keeps the HTTP routes (enrolment, the sign-in's code page), the UI, its audit
//! events, and which accounts must use MFA. The sign-in's pending step is Forge's
//! (`sessions::PendingToken`); there is no product flow row.
//!
//! With feature `legacy-recovery-codes` (`AsterDrive` only), a product's pre-Forge recovery codes
//! stay valid beside Forge's own: [`MfaStore::second_factor_in`] falls back to the product's
//! `LegacyRecoveryCodes` hook for a code Forge's table does not have, and replacing the codes
//! or removing the factors calls the hook to delete the legacy ones. TODO(1.0): this
//! compatibility path stays until 1.0; remove when the legacy recovery codes go (#399).
//!
//! ```ignore
//! // Startup.
//! let forge = ForgeMigrations::new()
//!     .extend(aster_forge_auth::accounts::migrations())
//!     .extend(aster_forge_auth::mfa::migrations());
//! let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
//! let accounts = AccountStore::connect(&ready, ())?;
//! let store = MfaStore::connect(&ready, MfaSecretKeys::new(master_key))?;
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
//! // Sign-in, in one auth transaction: the first factor (`FirstFactor::password` of the login
//! // `CredentialVerifier::admit` admitted, or a passkey) locks the account, then the second-factor step is the only way to a
//! // `SignedIn`, which alone issues the session.
//! let answer = with_transaction(&AuthConnection::new(&db), async |auth| {
//!     let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &first_factor).await? else {
//!         return Ok(Answer::SignInAgain);
//!     };
//!     let input = SecondFactorInput::Totp(&code); // or `None` on the first request
//!     let email_codes = flows.email_codes_in(&pending, &context).await?;
//!     Ok(match store.second_factor_in(pending, input, &login_budget, &email_codes).await? {
//!         SignInDecision::Completed(signed_in) => {
//!             let (_held, issued) = sessions.issue_in(signed_in, lifetimes).await?;
//!             Answer::Session(issued)
//!         }
//!         // The client brings the pending token back with the code: `Sessions::find_pending`,
//!         // then `AccountStore::continue_sign_in`, then this step again.
//!         SignInDecision::SecondFactorNeeded(pending_token) => Answer::AskForCode(pending_token),
//!         SignInDecision::Rejected => Answer::Unauthorized, // commit: the attempt stays spent
//!         SignInDecision::Limited { retry_after } => Answer::TooManyRequests(retry_after),
//!         SignInDecision::SignInAgain => Answer::SignInAgain,
//!     })
//! })
//! .await?;
//! // `second_factor_in` takes the budget attempt in the cache before any MFA store operation (the
//! // account's lock comes first). The attempt is not part of the transaction: a rollback restores
//! // the code or step, never the attempt.
//! ```

mod budget;
#[cfg(feature = "migrations")]
mod import;
#[cfg(feature = "legacy-recovery-codes")]
mod legacy;
#[cfg(feature = "migrations")]
mod migrations;
mod recovery;
mod store;
mod totp;

pub use crate::shared::setting::{RecoveryCodeCount, RecoveryCodeCountBounds};
pub use budget::{SecondFactorBudget, SecondFactorBudgetError};
#[cfg(feature = "migrations")]
pub use import::{
    ImportedTotp, TotpImport, TotpImportCheck, TotpImportError, TotpImportOutcome,
    TotpImportProblem, TotpImportReport, TotpImportSecret, TotpRefusal, TotpRefusals,
};
#[cfg(feature = "legacy-recovery-codes")]
pub use legacy::{
    LegacyRecoveryCodeOutcome, LegacyRecoveryCodes, LegacyRecoveryCodesError,
    LegacyRecoveryCodesFuture,
};
#[cfg(feature = "migrations")]
pub use migrations::migrations;
pub use recovery::{DEFAULT_RECOVERY_CODES, RECOVERY_CODE_CHARS, RecoveryCodes};
pub use store::EmailCodeError;
pub use store::{
    MAX_TOTP_LABEL_BYTES, MFA_DOMAIN, MfaField, MfaFieldProblem, MfaRemoval, MfaSecretKeys,
    MfaStatus, MfaStore, MfaStoreError, SecondFactorOutcome, TOTP_ENROLLMENT_TTL, TotpEnrollment,
};
pub(crate) use store::{Result, admit, lock_factor, totp_active_in};
pub use totp::{
    MAX_TOTP_SECRET_BYTES, MIN_TOTP_SECRET_BYTES, TOTP_DIGITS, TOTP_SECRET_BYTES, TOTP_SKEW_STEPS,
    TOTP_STEP_SECONDS, TotpStep,
};

#[cfg(test)]
mod tests;
