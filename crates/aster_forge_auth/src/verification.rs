//! One-time verification tokens and the mail allowances between sends (feature `verification`), in
//! Forge-owned tables: the links and codes of the account flows (activation, password reset), and
//! the product's own (email change and email codes until K6, its invitations).
//!
//! - [`VerificationTokenStore`] owns `aster_forge_auth_verification_tokens` (domain
//!   [`VERIFICATION_DOMAIN`], `com.astercosm.forge.auth`). It issues a link or a code per
//!   [`VerificationPurpose`] and [`VerificationSubject`] (issuing again supersedes; a live link
//!   is mailed again rather than replaced), finds a link without a lock so the product learns
//!   whom it is for, and consumes links and codes once. Secrets are stored only as hashes; a
//!   link's secret is derived under the link key ([`TokenKeys`]), so only the key's holder can mail
//!   it again.
//! - [`CooldownStore`] owns `aster_forge_auth_verification_cooldowns` (same domain): how often
//!   something is sent per purpose and [`CooldownSubject`] (an address, an account, a flow, or
//!   a requester and an address), as an [`Allowance`] of windows (`count` per `period`) whose
//!   takes are stored slots. A take is all or nothing across windows and subjects, never
//!   extends a wait, and commits or rolls back with the send's transaction. Subjects are stored
//!   only as keyed digests ([`CooldownKey`]).
//! - The stores read the clock set on the `ForgeReady` they were connected from, only after the
//!   row lock (`aster_forge_db::clock::Clock`, #286).
//! - Every write runs in the product's transaction through an [`AuthTxn`](crate::AuthTxn) at
//!   the [`Cooldown`](crate::stage::Cooldown) or [`Token`](crate::stage::Token) stage of the
//!   lock order, in a transaction of an [`AuthConnection`](crate::AuthConnection), so the
//!   product's own writes and the token's commit or roll back together. An account subject is built only from a
//!   transaction that holds the account ([`VerificationSubject::account_of`]), which only the account
//!   store's locks give (feature `accounts`, which `verification` implies).
//! - Deleting an account deletes both its tokens and its allowance slots in the deleting transaction
//!   ([`CooldownStore::delete_account_in`], then [`VerificationTokenStore::delete_account_in`]):
//!   a later account with the same id would inherit what is left.
//! - `migrations()` (with feature `migrations`) is the auth domain's migration set (both
//!   tables); connecting a store without it fails at startup naming the table.
//!
//! The product keeps what the token means (which purposes exist, what confirming one changes),
//! which subjects are limited and how much, the mail, the URL and its error answers (a request
//! over its allowance may answer exactly as a sent one).
//!
//! A password reset and an account's activation are not built on these stores by the product:
//! they are `AccountFlows`' (feature `flows`), which also own the account's writes. The example
//! is a link of the product's own, confirming a product row (an invitation to a team, say).
//!
//! ```no_run
//! # use aster_forge_auth::stage::{Cooldown, Token};
//! # use aster_forge_auth::verification::{
//! #     Allowance, AllowanceDecision, CooldownKey, CooldownStore,
//! #     CooldownStoreError, CooldownSubject, Lifetime, LinkSecret, TokenKeys, TokenTtl,
//! #     VerificationPurpose, VerificationStoreError, VerificationSubject, VerificationTokenStore,
//! # };
//! # use aster_forge_auth::accounts::{AccountLock, AccountStore, AccountStoreError};
//! # use aster_forge_auth::{AccountId, AuthConnection};
//! # use aster_forge_db::transaction::with_transaction;
//! # use aster_forge_crypto::MasterKey;
//! # use aster_forge_db::DbError;
//! # use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
//! # use aster_forge_utils::reverse_dns::ReverseDns;
//! # use aster_forge_validation::email::NormalizedEmail;
//! # use sea_orm::{ConnectionTrait, DatabaseConnection};
//! /// The product's error. Both stores' errors (and the database's, for begin and commit)
//! /// convert into it, so one `?` serves the cooldown and the token in one callback.
//! #[derive(Debug)]
//! enum AppError {
//!     Database(DbError),
//!     Tokens(VerificationStoreError),
//!     Cooldowns(CooldownStoreError),
//!     Accounts(AccountStoreError),
//!     Rejected,
//! }
//! impl From<AccountStoreError> for AppError {
//!     fn from(error: AccountStoreError) -> Self { Self::Accounts(error) }
//! }
//! impl From<DbError> for AppError {
//!     fn from(error: DbError) -> Self { Self::Database(error) }
//! }
//! impl From<VerificationStoreError> for AppError {
//!     fn from(error: VerificationStoreError) -> Self { Self::Tokens(error) }
//! }
//! impl From<CooldownStoreError> for AppError {
//!     fn from(error: CooldownStoreError) -> Self { Self::Cooldowns(error) }
//! }
//! impl std::fmt::Display for AppError {
//!     fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
//!         formatter.write_str("the request failed")
//!     }
//! }
//! impl std::error::Error for AppError {}
//! # async fn accept_invitation(_: &impl ConnectionTrait, _: AccountId) -> Result<(), AppError> { Ok(()) }
//! # async fn send_invitation_mail(_: &str, _: chrono::DateTime<chrono::Utc>) {}
//! # async fn example(
//! #     db: DatabaseConnection, ready: ForgeReady, accounts: AccountStore, master_key: MasterKey,
//! #     invitation_allowance: Allowance, account: AccountId, email: NormalizedEmail,
//! #     link: &str,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! const INVITATION: VerificationPurpose =
//!     VerificationPurpose::new(ReverseDns::new("com.example.product.team-invitation"));
//!
//! // Startup: `ready` is what `run_product_migrations` returned with `verification::migrations()`
//! // extended and the process's `Clock` passed (the stores read that clock); `invitation_allowance`
//! // is an `Allowance` built from the configuration (one a minute and four an hour, say).
//! let tokens = VerificationTokenStore::connect(&ready, TokenKeys::derive(&master_key))?;
//! let cooldowns = CooldownStore::connect(&ready, CooldownKey::derive(&master_key))?;
//!
//! // Request: lock the account, plan the link (the live one again, or a new one), take the
//! // address's allowance, then mail. While the allowance is used up nothing is issued or sent.
//! let issued = with_transaction(&AuthConnection::new(&db), async |auth| -> Result<_, AppError> {
//!     let AccountLock::Held(held) = accounts.lock(auth, account).await? else {
//!         return Ok(None);
//!     };
//!     let subject = VerificationSubject::account_of(held.auth())?;
//!     let plan = tokens.plan_link_in(held.auth(), &INVITATION, &subject, None).await?;
//!     let cooling = held.advance::<Cooldown>();
//!     let address = [CooldownSubject::Address(&email)];
//!     let decision = cooldowns
//!         .try_take_in(cooling.auth(), &INVITATION, &address, &invitation_allowance)
//!         .await?;
//!     if let AllowanceDecision::UsedUp { .. } = decision {
//!         return Ok(None);
//!     }
//!     let token = cooling.advance::<Token>();
//!     let lifetime = Lifetime::new(TokenTtl::secs::<3600>());
//!     Ok(Some(tokens.mail_link_in(token.auth(), plan, lifetime).await?))
//! })
//! .await?;
//! // Mail after the commit, naming the expiry; a repeat mails the same link, so each mail gets
//! // an idempotency key of its own.
//! if let Some(issued) = issued {
//!     send_invitation_mail(issued.secret().expose(), issued.expires_at()).await;
//! }
//!
//! // Confirmation: find the link, lock its account, consume it.
//! let secret = LinkSecret::parse(link).ok_or(AppError::Rejected)?;
//! let found = tokens.find_link(&INVITATION, &secret).await?.ok_or(AppError::Rejected)?;
//! let account = found.subject().account().ok_or(AppError::Rejected)?;
//! // Consume the link and accept the invitation (the product's own row) in one transaction: a
//! // failed write rolls the consumption back, so the user can retry.
//! with_transaction(&AuthConnection::new(&db), async |auth| -> Result<(), AppError> {
//!     let AccountLock::Held(held) = accounts.lock(auth, account).await? else {
//!         return Err(AppError::Rejected); // deleted meanwhile
//!     };
//!     let token = held.advance::<Token>();
//!     let Some(_record) = tokens.consume_link_in(token.auth(), found).await? else {
//!         return Err(AppError::Rejected); // used, superseded or expired meanwhile: one answer
//!     };
//!     accept_invitation(&token.auth().transaction(), account).await?;
//!     Ok(())
//! })
//! .await?;
//! # Ok(())
//! # }
//! ```

#[cfg(any(feature = "flows", feature = "test-support"))]
mod cleanup;
mod cooldown;
mod error;
#[cfg(any(feature = "flows", feature = "test-support"))]
pub(crate) mod expiry;
#[cfg(feature = "migrations")]
mod migrations;
mod policy;
mod secret;
pub(crate) mod store;
mod subject;

pub use crate::shared::setting::{
    CodeAttempts, CodeAttemptsBounds, CodeDigits, CodeDigitsBounds, TokenTtl, TokenTtlBounds,
};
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
pub use policy::{CodePolicy, Lifetime};
pub use secret::{
    CODE_HASH_KEY_LABEL, IssueId, LINK_KEY_LABEL, LINK_SECRET_CHARS, LinkSecret, TokenKeys,
};
#[cfg(feature = "test-support")]
pub use store::VerificationTokenSnapshot;
pub use store::{
    CodeVerdict, FoundLink, IssuedCode, IssuedLink, LinkPlan, PendingVerification,
    VERIFICATION_DOMAIN, VerificationKind, VerificationRecord, VerificationTokenStore,
};
pub use subject::{
    MAX_SUBJECT_BYTES, MAX_TARGET_BYTES, VerificationPurpose, VerificationSubject,
    VerificationTarget,
};

#[cfg(test)]
mod tests;
