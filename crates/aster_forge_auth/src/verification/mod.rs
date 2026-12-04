//! One-time verification tokens (feature `verification`): links and codes in a Forge-owned
//! table, for account activation, password reset, email change and email codes.
//!
//! - [`VerificationTokenStore`] owns `aster_forge_auth_verification_tokens` (domain
//!   [`DOMAIN`], `com.astercosm.forge.auth`). It issues a link or a code per
//!   [`VerificationPurpose`] and [`VerificationSubject`] (issuing again supersedes), finds a
//!   link without a lock so the product learns whom it is for, and consumes links and codes
//!   once. Secrets are stored only as hashes.
//! - The clock is passed to each call (`&dyn Clock`) and read after the row lock.
//! - Every write runs in the product's transaction through an [`AuthTxn`](crate::AuthTxn) at
//!   the [`Token`](crate::stage::Token) stage of the lock order, inside one
//!   [`with_auth_transaction`](crate::with_auth_transaction) call, so the product's own writes
//!   and the token's commit or roll back together. An account subject is built only from a
//!   transaction that holds the account ([`VerificationSubject::account_of`]).
//! - `migrations()` (with feature `migrations`) is the auth domain's migration set; connecting
//!   the store without it fails at startup naming the table.
//!
//! The product keeps what the token means (which purposes exist, what confirming one changes),
//! the mail, the URL and its error answers.
//!
//! ```ignore
//! // Startup.
//! let forge = ForgeMigrations::new().extend(aster_forge_auth::verification::migrations());
//! let ready = run_product_migrations::<Migrator>(&db, forge, &options).await?;
//! let tokens = VerificationTokenStore::connect_with(&ready, CodeHashKey::derive(&master_key))?;
//! const RESET: VerificationPurpose =
//!     VerificationPurpose::new(ReverseDns::new("com.example.product.password-reset"));
//!
//! // Request: lock the account, then issue (superseding an earlier link).
//! let issued = with_auth_transaction(&db, async |auth| {
//!     lock_account_row(auth.transaction(), account).await?;
//!     let account = auth.account_locked(account);
//!     let subject = VerificationSubject::account_of(&account)?;
//!     let token = account.advance::<Token>();
//!     tokens.issue_link_in(&token, &SystemClock, &RESET, &subject, None, Lifetime::from_secs(3600)?).await
//! })
//! .await?;
//! send_reset_mail(issued.secret().expose(), issued.issue_id()).await;
//!
//! // Confirmation: find the link, lock its account, consume it.
//! let secret = LinkSecret::parse(&query.token).ok_or(Rejected)?;
//! let found = tokens.find_link(&SystemClock, &RESET, &secret).await?.ok_or(Rejected)?;
//! let account = found.subject().account().ok_or(Rejected)?;
//! // Consume the link and change the password in one transaction: a failed change rolls the
//! // consumption back, so the user can retry.
//! with_auth_transaction(&db, async |auth| {
//!     lock_account_row(auth.transaction(), account).await?;
//!     let token = auth.account_locked(account).advance::<Token>();
//!     let Some(_record) = tokens.consume_link_in(&token, &SystemClock, found).await? else {
//!         return Err(Rejected.into()); // used, superseded or expired meanwhile: one answer
//!     };
//!     set_password(token.transaction(), account, &new_password_hash).await?;
//!     Ok(())
//! })
//! .await?;
//! ```

mod cleanup;
mod error;
#[cfg(feature = "migrations")]
mod migrations;
mod policy;
mod secret;
pub(crate) mod store;
mod subject;

pub use error::{VerificationField, VerificationFieldProblem, VerificationStoreError};
#[cfg(feature = "migrations")]
pub use migrations::migrations;
pub use policy::{
    CodePolicy, Lifetime, MAX_CODE_ATTEMPTS, MAX_CODE_DIGITS, MAX_LIFETIME_SECS, MIN_CODE_DIGITS,
};
pub use secret::{
    CODE_HASH_KEY_LABEL, CodeHashKey, IssueId, LINK_SECRET_CHARS, LinkSecret,
    MAX_CODE_HASH_KEY_BYTES, MIN_CODE_HASH_KEY_BYTES,
};
pub use store::{
    CodeVerdict, DOMAIN, FoundLink, IssuedCode, IssuedLink, PendingVerification, VerificationKind,
    VerificationRecord, VerificationTokenStore,
};
pub use subject::{
    MAX_SUBJECT_BYTES, MAX_TARGET_BYTES, VerificationPurpose, VerificationSubject,
    VerificationTarget,
};

#[cfg(test)]
mod tests;
